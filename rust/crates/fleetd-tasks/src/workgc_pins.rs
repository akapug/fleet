//! One repository so held 44,979 of them in 60,000 refs, and git reads every ref on each fetch and push. This pass
//! takes a pin whose commit is still named by the trunk or by another pin.
//!
//! WHAT MUST HOLD FOR EACH. The commit is an ancestor of the trunk's tip, or of (or the same as) the commit of a pin that
//! stays. One `git rev-list` over every pin proves it; the deletion is one transaction that also verifies the trunk and
//! each pin it relies on at the commit they were read at, under git's own locks, so a holder that moved or went in between
//! fails the whole of it and nothing goes. A branch or a remote's branch is no holder: those go by themselves. Trees,
//! blobs, symbolic refs and every ref outside the namespace (`refs/rescue/trash` above all) are not looked at. The list of
//! what goes, commit and name, is on disk before the first ref does, each pass under a name of its own.
//!
//! IT ONLY SAYS UNTIL A HOST SAYS FROM WHEN. `work.gc_pins_since` (an ISO time) is the switch: empty, or a time still to
//! come, and an applying pass names its count as a dry run does and takes nothing.

use super::{is_oid, storage_problem, GcGit};
use crate::settings::Settings;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::revlist_cache::{packed_refs_has_prefix_status, resolve_ref_sha_no_spawn, PackedPrefixStatus};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Most pins one pass takes: one transaction, half a second of git's ref locks for these many in a store of 45,000.
const PER_PASS: usize = 5_000;
const PIN_PLAN_CACHE_MAX: usize = 32;
const LOOSE_SPACE_WALK_CAP: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinPlanKey {
    common: PathBuf,
    space: String,
    trunk: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinPlanStamp {
    trunk_oid: String,
    packed_refs: Option<FileStamp>,
    loose_space_fp: u64,
    pack_dir: Option<FileStamp>,
    config: Option<FileStamp>,
}

#[derive(Clone, Copy, Debug)]
struct PinPlanSummary {
    all: usize,
    going: usize,
}

type PinPlanCache = Vec<(PinPlanKey, PinPlanStamp, PinPlanSummary)>;
static PIN_PLAN_CACHE: OnceLock<Mutex<PinPlanCache>> = OnceLock::new();

fn pin_plan_cache() -> &'static Mutex<PinPlanCache> {
    PIN_PLAN_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![pin_plan_cache_census()]));
        Mutex::new(Vec::new())
    })
}

fn pin_plan_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new("tasks.workgc.pin_plan_cache", "workgc_pins.rs:PIN_PLAN_CACHE", "PIN_PLAN_CACHE_MAX")
        .bound(PIN_PLAN_CACHE_MAX);
    let Some(held) = PIN_PLAN_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, c| {
        let bytes: usize = c.iter().map(|(k, s, _)| {
            k.common.as_os_str().len() + k.space.len() + k.trunk.len() + s.trunk_oid.len() + 192
        }).sum();
        r.entries(c.len()).bytes(bytes as u64)
    })
}

fn settled_regular_opt(path: &Path) -> Option<Option<FileStamp>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Some(None),
        Ok(m) if m.file_type().is_file() => {
            let st = FileStamp::from_meta(&m);
            st.settled().then_some(Some(st))
        }
        _ => None,
    }
}

fn dir_stamp_opt(path: &Path) -> Option<Option<FileStamp>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Some(None),
        Ok(m) if m.file_type().is_dir() => Some(Some(FileStamp::from_meta(&m))),
        _ => None,
    }
}

fn loose_space_fingerprint(dir: &Path) -> Option<u64> {
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0usize;
    let mut items: Vec<(PathBuf, FileStamp)> = Vec::new();
    while let Some(cur) = stack.pop() {
        let rd = match std::fs::read_dir(&cur) {
            Ok(rd) => rd,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
                if cur == dir {
                    return Some(0);
                }
                return None;
            }
            Err(_) => return None,
        };
        for entry in rd {
            let entry = entry.ok()?;
            seen += 1;
            if seen > LOOSE_SPACE_WALK_CAP {
                return None;
            }
            let p = entry.path();
            let m = std::fs::symlink_metadata(&p).ok()?;
            let st = FileStamp::from_meta(&m);
            if m.file_type().is_dir() {
                stack.push(p.clone());
                items.push((p, st));
            } else if m.file_type().is_file() && st.settled() {
                items.push((p, st));
            } else {
                return None;
            }
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h: u64 = 0xcbf29ce484222325;
    for (p, st) in items {
        for b in p.as_os_str().as_encoded_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100000001b3);
        }
        for v in [st.dev, st.ino, st.len, st.mtime_ns() as u64, st.ctime_ns() as u64] {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    Some(h)
}

fn pin_plan_stamp(root: &Path, common: &Path, space: &str, trunk: &str) -> Option<PinPlanStamp> {
    if crate::git::has_git_bin_override()
        || common.join("reftable").exists()
        || common.join("shallow").exists()
    {
        return None;
    }
    let trunk_oid = resolve_ref_sha_no_spawn(root, trunk)?;
    let packed_refs = settled_regular_opt(&common.join("packed-refs"))?;
    let loose_space_fp = loose_space_fingerprint(&common.join(space))?;
    let pack_dir = dir_stamp_opt(&common.join("objects").join("pack"))?;
    let config = settled_regular_opt(&common.join("config"))?;
    Some(PinPlanStamp { trunk_oid, packed_refs, loose_space_fp, pack_dir, config })
}

fn pin_plan_cache_get(key: &PinPlanKey, stamp: &PinPlanStamp) -> Option<PinPlanSummary> {
    let mut held = pin_plan_cache().lock().unwrap_or_else(|e| e.into_inner());
    let pos = held.iter().position(|(k, s, _)| k == key && s == stamp)?;
    let entry = held.remove(pos);
    let summary = entry.2;
    held.push(entry);
    Some(summary)
}

fn pin_plan_cache_put(key: PinPlanKey, stamp: PinPlanStamp, summary: PinPlanSummary) {
    let mut held = pin_plan_cache().lock().unwrap_or_else(|e| e.into_inner());
    fleetd_infra::filecache::hold_newest(&mut held, PIN_PLAN_CACHE_MAX, (key, stamp, summary), |a, b| a.0 == b.0);
}

fn pin_plan_cache_evict(key: &PinPlanKey) {
    if let Some(c) = PIN_PLAN_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(k, _, _)| k != key);
    }
}

fn format_dry_pin_line(trunk: &str, from: &str, open: bool, all: usize, going_len: usize) -> String {
    let now = going_len.min(PER_PASS);
    let said = format!("{going_len} of {all} pinned commit(s) are held by {trunk} or by another pin");
    let shut = match from {
        _ if open => String::new(),
        "" => ", once work.gc_pins_since is set".into(),
        at => format!(", from {at} on"),
    };
    format!("fab work gc: {said}: {now} pin(s) would go{shut}")
}

#[derive(Default)]
pub(super) struct Pins {
    pub lines: Vec<String>,
    pub retired: usize,
    pub failed: Option<String>,
}

/// A pin that may go, `(ref, commit)`, and the pin that holds its commit; None when the trunk does.
type Going = ((String, String), Option<(String, String)>);

pub(super) fn retire(state_root: &Path, root: &Path, common: Option<&Path>, trunk: Option<&str>, settings: &Settings, gc: &GcGit, apply: bool) -> Pins {
    let mut out = Pins::default();
    let (Some(common), Some(trunk)) = (common, trunk.and_then(crate::vcs::trunk_ref_full)) else { return out };
    let from = settings.gc_pins_since.as_str();
    let since = crate::clock::parse_stamp(from);
    if since.is_none() && !from.is_empty() {
        let why = format!("work.gc_pins_since wants an ISO time, not {from:?}");
        out.lines.push(format!("fab work gc: the pins stay: {why}"));
        out.failed = Some(why);
        return out;
    }
    let open = since.is_some_and(|at| at <= crate::clock::now());
    let space = settings.retire.rescue_namespace.trim_end_matches('/');
    let cache_key = space.starts_with("refs/rescue/").then(|| PinPlanKey {
        common: std::fs::canonicalize(common).unwrap_or_else(|_| common.to_path_buf()),
        space: space.to_owned(),
        trunk: trunk.clone(),
    });
    let pre_stamp = cache_key.as_ref().and_then(|_| pin_plan_stamp(root, common, space, &trunk));
    if let (Some(key), Some(st)) = (cache_key.as_ref(), pre_stamp.as_ref()) {
        if let Some(cached) = pin_plan_cache_get(key, st) {
            if cached.going == 0 {
                return out;
            }
            if !apply || !open {
                out.lines.push(format_dry_pin_line(&trunk, from, open, cached.all, cached.going));
                return out;
            }
        }
    }
    let done = plan(root, common, &trunk, settings, gc).and_then(|(tip, all, going)| {
        if let Some(key) = cache_key.as_ref() {
            if (!apply || !open || going.is_empty())
                && pre_stamp.is_some()
                && pin_plan_stamp(root, common, space, &trunk) == pre_stamp
            {
                if let Some(st) = pre_stamp.clone() {
                    pin_plan_cache_put(key.clone(), st, PinPlanSummary { all, going: going.len() });
                }
            } else {
                pin_plan_cache_evict(key);
            }
        }
        if going.is_empty() { return Ok(None); }
        let now = going.len().min(PER_PASS);
        let said = format!("{} of {all} pinned commit(s) are held by {trunk} or by another pin", going.len());
        if !apply || !open {
            let shut = match from { _ if open => String::new(), "" => ", once work.gc_pins_since is set".into(), at => format!(", from {at} on") };
            return Ok(Some((format!("{said}: {now} pin(s) would go{shut}"), 0)));
        }
        let list = take(state_root, root, common, (&trunk, &tip), settings, gc, &going[..now])?;
        Ok(Some((format!("{said}: {now} pin(s) went, listed in {}", list.display()), now)))
    });
    match done {
        Ok(None) => {}
        Ok(Some((line, n))) => { out.lines.push(format!("fab work gc: {line}")); out.retired = n; }
        Err(why) => {
            if let Some(key) = cache_key.as_ref() {
                pin_plan_cache_evict(key);
            }
            out.lines.push(format!("fab work gc: the pins stay: {why}"));
            out.failed = Some(why);
        }
    }
    out
}

/// The trunk's tip, how many commits are pinned, and the pins that may go: the trunk's first, then the other pins'.
fn plan(root: &Path, common: &Path, trunk: &str, settings: &Settings, gc: &GcGit) -> Result<(String, usize, Vec<Going>), String> {
    let space = settings.retire.rescue_namespace.trim_end_matches('/');
    if !space.starts_with("refs/rescue/") { return Err("work.gc_rescue_namespace must remain below refs/rescue/".into()); }
    let read = |args: &[&str], stdin: Option<&[u8]>, what: &str| {
        let ran = gc.call(root, args, stdin);
        if ran.ok() && ran.err.is_empty() { Ok(ran.out) } else { Err(format!("{what} did not read ({})", ran.err)) }
    };
    if !any_pin(common, space) { return Ok((String::new(), 0, Vec::new())); }
    let pins: BTreeMap<String, String> = read(&["for-each-ref", "--format=%(objecttype) %(objectname) %(refname) %(symref)", &format!("{space}/")], None, "the pins")?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            // Only the shape retire writes: <namespace>/<room>/<the commit's own id>.
            (f.len() == 4 && f[0] == "commit" && f[3].is_empty() && is_oid(f[1]) && f[2].rsplit('/').next() == Some(f[1]))
                .then(|| (f[2].to_owned(), f[1].to_owned()))
        })
        .collect();
    if pins.is_empty() { return Ok((String::new(), 0, Vec::new())); }
    if let Some(problem) = storage_problem(root, Some(common), gc) { return Err(problem); }
    let tip = read(&["rev-parse", "--verify", &format!("{trunk}^{{commit}}")], None, "the trunk")?.trim().to_owned();
    if !is_oid(&tip) { return Err("the trunk did not read".into()); }
    let asked: BTreeSet<&str> = pins.values().map(String::as_str).collect();
    let stdin = asked.iter().fold(String::new(), |s, o| s + o + "\n");
    // Children before parents, so by a commit's own line every pinned child has named what holds it.
    let walk = read(&["rev-list", "--topo-order", "--parents", "--stdin", "--not", &tip], Some(stdin.as_bytes()), "the pinned commits")?;
    let mut under: HashMap<&str, &str> = HashMap::new();
    let mut off: BTreeSet<&str> = BTreeSet::new();
    for line in walk.lines() {
        let mut ids = line.split(' ');
        let Some(commit) = ids.next() else { continue };
        off.insert(commit);
        // Every commit listed is reached from a pinned one, and one no listed commit names as its parent is pinned itself.
        let holder = under.get(commit).copied().unwrap_or(commit);
        for parent in ids { under.entry(parent).or_insert(holder); }
    }
    let mut stays: HashMap<&str, &str> = HashMap::new();
    for (name, oid) in &pins {
        if off.contains(oid.as_str()) && !under.contains_key(oid.as_str()) { stays.entry(oid).or_insert(name); }
    }
    let (mut landed, mut covered) = (Vec::new(), Vec::new());
    for (name, oid) in &pins {
        let pin = (name.clone(), oid.clone());
        if !off.contains(oid.as_str()) { landed.push((pin, None)); continue; }
        let holder = under.get(oid.as_str()).copied().unwrap_or(oid);
        let by = *stays.get(holder).ok_or_else(|| format!("{name} has no holder; git's answer does not add up"))?;
        if by != name { covered.push((pin, Some((by.to_owned(), holder.to_owned())))); }
    }
    landed.append(&mut covered);
    Ok((tip, pins.len(), landed))
}

/// Whether the store holds a ref in the namespace, from its own files: a repository with none starts no git for it. Only a
/// file that is not there says none; one that does not read says yes, and git is asked.
fn any_pin(common: &Path, space: &str) -> bool {
    let absent = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let loose = match std::fs::read_dir(common.join(space)) {
        Ok(mut names) => names.next().is_some(),
        Err(e) => !absent(&e),
    };
    // fail-open-allow: only absent/missing answers no; unreadable packed-refs answers yes so git reads the refs itself
    loose || matches!(
        packed_refs_has_prefix_status(common, &format!("{space}/")),
        PackedPrefixStatus::Present | PackedPrefixStatus::Unreadable
    )
}

/// The deletion: the list on disk, then one transaction. Answers where the list is.
fn take(state_root: &Path, root: &Path, common: &Path, trunk: (&str, &str), settings: &Settings, gc: &GcGit, going: &[Going]) -> Result<std::path::PathBuf, String> {
    let holders: BTreeSet<(&str, &str)> = going.iter().filter_map(|(_, by)| by.as_ref()).map(|(n, o)| (n.as_str(), o.as_str())).chain([trunk]).collect();
    let mut tx = String::from("start\n");
    for (name, oid) in holders { tx.push_str(&format!("option no-deref\nverify {name} {oid}\n")); }
    let mut list = format!("# pins taken from {}; one comes back with: git update-ref REF COMMIT\n", common.display());
    for ((name, oid), by) in going {
        tx.push_str(&format!("option no-deref\ndelete {name} {oid}\n"));
        list.push_str(&format!("{oid} {name} held by {}\n", by.as_ref().map_or(trunk.1, |(n, _)| n)));
    }
    tx.push_str("prepare\ncommit\n");
    let at = crate::retire::intent_dir(&crate::retire::Cx::new(settings, state_root), common)
        .join(format!("pins-gone-{}-{}.txt", crate::clock::iso(crate::clock::now()), &fleetd_infra::crypto::sha256_hex(tx.as_bytes())[..12]));
    let unlisted = |e: &dyn std::fmt::Display| format!("the list of what goes could not be written ({e})");
    std::fs::create_dir_all(at.parent().unwrap_or(state_root)).map_err(|e| unlisted(&e))?;
    // The name is this pass's alone, or nothing goes: an earlier list is the only way back for its pins.
    // fail-open-allow: no read; a name that is taken or cannot be made is the refusal below, and no pin goes
    std::fs::OpenOptions::new().write(true).create_new(true).open(&at).map_err(|e| unlisted(&e))?;
    fleetd_infra::fs::replace_atomic(&at, list.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| unlisted(&e))?;
    let ran = gc.call(root, &["update-ref", "--stdin"], Some(tx.as_bytes()));
    if ran.ok() { return Ok(at); }
    let _ = std::fs::remove_file(&at);
    Err(format!("the deletion did not commit, so nothing went ({})", ran.err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-C"]).arg(dir).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output().expect("git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// danger: stuck: workgc_pins any_pin reads multi-MB packed-refs whole and retire re-runs for-each-ref + rev-list on settled unchanged repos
    #[test]
    fn any_pin_binary_searches_and_retire_dry_hits_settled_cache() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("fleet-pins-s101-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let state = base.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "hello\n").unwrap();
        run_git(&repo, &["add", "f.txt"]);
        run_git(&repo, &["commit", "-m", "init"]);
        let head = run_git(&repo, &["rev-parse", "HEAD"]);
        let common = repo.join(".git");

        // Build >1.2 MiB sorted packed-refs with one rescue pin pointing to HEAD (covered by main).
        let mut body = String::from("# pack-refs with: peeled fully-peeled sorted \n");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        for i in 0..14_000u32 {
            body.push_str(&format!("{sha} refs/heads/lane/item-{i:05}-padding-for-realistic-ref-length\n"));
        }
        body.push_str(&format!("{head} refs/heads/main\n"));
        body.push_str(&format!("{head} refs/rescue/worktree/room-a/{head}\n"));
        assert!(body.len() > 1_200_000);
        let packed = common.join("packed-refs");
        std::fs::write(&packed, body.as_bytes()).unwrap();
        let _ = std::fs::remove_file(common.join("refs/heads/main"));

        // 1. any_pin must binary-search instead of reading >1.2 MiB whole.
        #[cfg(target_os = "linux")]
        {
            let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            assert!(any_pin(&common, "refs/rescue/worktree"));
            assert!(!any_pin(&common, "refs/rescue/absent"));
            let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
            assert!(d < 256 * 1024, "any_pin over >1.2 MiB sorted packed-refs must not read whole file (got {d} B)");
        }

        // Advance the thread-local test clock past the 2 s racy-clean settle window so FileStamp::settled() engages.
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
        let gc = GcGit::new(&git);
        let mut settings = Settings::from_values(&serde_json::Map::new()).unwrap();
        settings.gc_pins_since = String::new();

        // 2. First dry-run retire scans; second settled dry-run hits cache with 0 git calls and identical line.
        let first = retire(&state, &repo, Some(&common), Some("main"), &settings, &gc, true);
        assert!(first.failed.is_none() && first.lines.len() == 1, "first: {:?}", first.lines);
        let calls_after_first = gc.calls.get();
        let second = retire(&state, &repo, Some(&common), Some("main"), &settings, &gc, true);
        assert_eq!(second.lines, first.lines);
        assert_eq!(gc.calls.get(), calls_after_first, "settled unchanged dry-run retire must spawn 0 git calls");

        // 3. Opening gc_pins_since must NOT serve dry-run summary when pins can now be deleted.
        settings.gc_pins_since = "2001-01-01T00:00:00Z".into();
        let applied = retire(&state, &repo, Some(&common), Some("main"), &settings, &gc, true);
        assert!(applied.failed.is_none(), "applied failed: {:?}", applied.failed);
        assert_eq!(applied.retired, 1, "opening gc_pins_since must delete the pin instead of returning dry-run cache");

        let _ = std::fs::remove_dir_all(&base);
    }
}
