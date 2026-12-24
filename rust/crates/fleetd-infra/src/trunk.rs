//! The commit a seat's home or a new room starts from, and how far behind it a checkout is counted: one answer, from one
//! function, [`start_from`]. Today it is the main of the remote that the main branch tracks (`branch.main.remote`), else of
//! origin.

use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
const TRACKED_CACHE_MAX: usize = 32;

#[cfg(unix)]
struct TrackedEntry {
    path: PathBuf,
    stamp: crate::filecache::FileStamp,
    remote: Option<String>,
}

#[cfg(unix)]
static TRACKED_CACHE: OnceLock<Mutex<Vec<TrackedEntry>>> = OnceLock::new();

#[cfg(unix)]
fn tracked_cache() -> &'static Mutex<Vec<TrackedEntry>> {
    TRACKED_CACHE.get_or_init(|| {
        crate::heap::register(|| Some(vec![tracked_cache_census()]));
        Mutex::new(Vec::new())
    })
}

#[cfg(unix)]
fn tracked_cache_census() -> crate::heap::Reading {
    use crate::heap::Reading;
    let r = Reading::new(
        "infra.trunk.tracked_config",
        "trunk.rs:TRACKED_CACHE",
        "bounded stat-keyed cache of branch.main.remote from .git/config",
    )
    .bound(TRACKED_CACHE_MAX);
    let Some(held) = TRACKED_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, entries| {
        let bytes: usize = entries
            .iter()
            .map(|e| {
                std::mem::size_of::<TrackedEntry>()
                    + e.path.as_os_str().len()
                    + e.remote.as_ref().map_or(0, String::len)
            })
            .sum();
        r.entries(entries.len()).bytes(bytes as u64)
    })
}

fn parse_tracked_remote(config: &[u8]) -> Option<String> {
    let mut here = false;
    let mut found = None;
    for line in String::from_utf8_lossy(config).lines().map(str::trim) {
        if line.starts_with('[') { here = line == "[branch \"main\"]"; continue; }
        let Some((key, value)) = line.split_once('=').filter(|_| here) else { continue };
        if key.trim().eq_ignore_ascii_case("remote") { found = Some(value.trim().trim_matches('"').to_owned()); }
    }
    found.filter(|r| !r.is_empty() && !r.contains(['/', ':', '.']))
}

/// Under a remote, first found wins: its main, else the branch its HEAD names.
const REFS: [&str; 2] = ["main", "HEAD"];
/// Seconds one local git read may take.
const READ: Duration = Duration::from_secs(10);
/// How often a held fetch lock is asked for again.
const POLL: Duration = Duration::from_millis(100);
/// What a caller's own git call may have set and a call about another folder must not see.
pub const GIT_ENV: [&str; 6] = ["GIT_DIR", "GIT_INDEX_FILE", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_PREFIX"];

/// Times a fetch that lost to another is asked again, and the wait before each.
const RETRIES: u32 = 2;
const RETRY_PAUSE: Duration = Duration::from_secs(3);

/// Runs a fetch. One that another fetch beat to its ref was not refused: `brought` says whether that one already did the
/// work, else the same fetch is asked again, [`RETRIES`] times at most and never past `until`. Every other failure, and the
/// last of these, comes back as it was said.
pub fn past_other_fetches(mut fetch: impl FnMut() -> Result<(), String>, brought: impl Fn() -> bool, until: Option<Instant>) -> Result<(), String> {
    let mut retries = 0;
    loop {
        let Err(why) = fetch() else { return Ok(()) };
        if !(why.contains("incorrect old value provided") || why.contains("cannot lock ref")) { return Err(why); }
        if brought() { return Ok(()); }
        if retries == RETRIES || until.is_some_and(|u| u.saturating_duration_since(Instant::now()) <= RETRY_PAUSE) { return Err(why); }
        retries += 1;
        std::thread::sleep(RETRY_PAUSE);
    }
}

/// Where the start stands: the full ref it was read from and its commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trunk {
    pub name: String,
    pub sha: String,
}

impl Trunk {
    /// `origin/main`.
    pub fn short(&self) -> &str { self.name.trim_start_matches("refs/remotes/") }
    /// `main`, the branch's name at the remote.
    pub fn branch(&self) -> &str { self.short().split_once('/').map_or("", |(_, b)| b) }
    /// `origin`, the remote it is read from.
    pub fn remote(&self) -> &str { self.short().split_once('/').map_or("", |(r, _)| r) }
}

/// The remote the repository's own configuration names for its main branch. Read from the file (memoized per
/// settled stat stamp so hooks and seat cards never re-read large `.git/config` files), since a hook asks too.
fn tracked(repo: &Path) -> Option<String> {
    let (_, common) = crate::revlist_cache::gitdirs_no_spawn(repo)?;
    let config_path = common.join("config");
    #[cfg(unix)]
    {
        let Some(stamp) = crate::filecache::FileStamp::of_file(&config_path) else {
            let mut held = tracked_cache().lock().unwrap_or_else(|e| e.into_inner());
            held.retain(|e| e.path != config_path);
            return None;
        };
        let settled = stamp.settled();
        if settled {
            let mut held = tracked_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|e| e.path == config_path && e.stamp == stamp) {
                let remote = held[pos].remote.clone();
                crate::filecache::touch(&mut held, pos);
                return remote;
            }
        }
        let config = crate::fs::read_regular(&config_path).ok()?;
        let found = parse_tracked_remote(&config);
        let mut held = tracked_cache().lock().unwrap_or_else(|e| e.into_inner());
        if settled {
            crate::filecache::hold_newest(
                &mut held,
                TRACKED_CACHE_MAX,
                TrackedEntry { path: config_path, stamp, remote: found.clone() },
                |a, b| a.path == b.path,
            );
        } else {
            held.retain(|e| e.path != config_path);
        }
        found
    }
    #[cfg(not(unix))]
    {
        let config = crate::fs::read_regular(&config_path).ok()?;
        parse_tracked_remote(&config)
    }
}

fn git(repo: &Path, args: &[&str], local: bool, left: Duration) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false"]).arg("-C").arg(repo).args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    for name in GIT_ENV { cmd.env_remove(name); }
    // A fetch needs the account's credential helper, which only the global configuration names.
    if local { cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1"); }
    let ran = crate::child::bounded(&mut cmd, None, left).map_err(|e| format!("git {} did not run: {e}", args[0]))?;
    if !ran.finished() { return Err(format!("git {} did not finish in {}s", args[0], left.as_secs())); }
    if !ran.ok() { return Err(format!("git {} refused ({})", args[0], ran.err_text().split_whitespace().collect::<Vec<_>>().join(" "))); }
    Ok(ran.out_text().trim().to_owned())
}

fn read(repo: &Path) -> Option<Trunk> {
    let own = tracked(repo).filter(|r| r != "origin");
    let remotes: Vec<&str> = own.as_deref().into_iter().chain(["origin"]).collect();
    remotes.into_iter().flat_map(|remote| REFS.map(|r| format!("refs/remotes/{remote}/{r}"))).find_map(|r| {
        let sha = crate::revlist_cache::resolve_ref_sha_no_spawn(repo, &r)
            .or_else(|| git(repo, &["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")], true, READ).ok().filter(|s| !s.is_empty()))?;
        let name = if r.ends_with("/HEAD") { git(repo, &["rev-parse", "--symbolic-full-name", &r], true, READ).ok().filter(|s| !s.is_empty())? } else { r };
        Some(Trunk { name, sha })
    })
}

/// The commit a home or a room of `repo` (any checkout of it) starts from; `None` when the repository names no trunk.
/// With a deadline it is fetched first, one fetch at a time for each repository, and "Err" says why it was not; without
/// one it is what the last fetch left.
pub fn start_from(repo: &Path, fetch: Option<Instant>) -> Result<Option<Trunk>, String> {
    let old = read(repo);
    let (Some(old), Some(until)) = (old.as_ref(), fetch) else { return Ok(old) };
    let left = || until.saturating_duration_since(Instant::now());
    let common = PathBuf::from(git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"], true, READ)?);
    let _turn = crate::fs::LockGuard::exclusive_until(&common.join("fleet-trunk-fetch.lock"), until, POLL).map_err(|e| format!("another fetch did not end: {e}"))?;
    if left().is_zero() { return Err("no time was left for the fetch".to_owned()); }
    let (spec, before) = (format!("+refs/heads/{}:{}", old.branch(), old.name), read(repo));
    past_other_fetches(
        || git(repo, &["fetch", "--quiet", "--no-tags", "--no-auto-maintenance", old.remote(), &spec], false, left()).map(drop),
        || read(repo) != before,
        Some(until),
    )?;
    Ok(read(repo))
}

/// git in `dir` under no account's configuration, for the fixtures here.
#[cfg(any(test, feature = "test-support"))]
pub fn fixture_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A clone one commit behind its remote whose next fetch is beaten to `origin/main`: another fetch runs while it waits
/// for its pack, after git has read the ref's old value. Answers the clone and the remote's newest commit.
#[cfg(any(test, feature = "test-support"))]
pub fn beaten_clone(root: &Path) -> (PathBuf, String) {
    let (remote, home, hook) = (root.join("remote"), root.join("home"), root.join("other-fetch.sh"));
    std::fs::create_dir_all(&remote).unwrap();
    fixture_git(&remote, &["init", "-q", "-b", "main"]);
    fixture_git(&remote, &["commit", "-q", "--allow-empty", "-m", "c0"]);
    fixture_git(root, &["clone", "-q", remote.to_str().unwrap(), home.to_str().unwrap()]);
    fixture_git(&remote, &["commit", "-q", "--allow-empty", "-m", "c1"]);
    let new = fixture_git(&remote, &["rev-parse", "HEAD"]);
    std::fs::write(&hook, format!("env -u GIT_DIR git -C '{}' fetch -q --no-write-fetch-head '{}' +main:refs/remotes/origin/main </dev/null >&2\nexec \"$@\"\n", home.display(), remote.display())).unwrap();
    fixture_git(&home, &["config", "remote.origin.uploadpack", &format!("git -c uploadpack.packObjectsHook='sh {}' upload-pack", hook.display())]);
    (home, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::fixture_git as run;

    #[test]
    fn a_fetch_that_another_fetch_beat_to_the_ref_goes_on_from_what_that_one_brought() {
        let root = std::env::temp_dir().join(format!("trunk-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, new) = beaten_clone(&root);
        let got = start_from(&home, Some(Instant::now() + Duration::from_secs(60))).unwrap().unwrap();
        assert_eq!(got.sha, new);
        // A lock the other still holds has brought nothing yet: the same fetch is asked again.
        let mut said = ["error: cannot lock ref 'refs/remotes/origin/main': File exists", ""].into_iter();
        let asked = past_other_fetches(|| match said.next() { Some("") => Ok(()), why => Err(why.unwrap_or("asked too often").to_owned()) }, || false, None);
        assert_eq!((asked, said.next()), (Ok(()), None));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_start_is_the_remotes_main_as_last_fetched_or_fetched_now_and_a_failed_fetch_is_an_error() {
        let root = std::env::temp_dir().join(format!("trunk-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (tag, branch) in [("main", "main"), ("other", "trunk")] {
            let (remote, home) = (root.join(tag), root.join(format!("{tag}-home")));
            std::fs::create_dir_all(&remote).unwrap();
            run(&remote, &["init", "-q", "-b", branch]);
            run(&remote, &["commit", "-q", "--allow-empty", "-m", "c0"]);
            assert_eq!(start_from(&remote, None), Ok(None), "a repository with no remote names no trunk");
            run(&root, &["clone", "-q", remote.to_str().unwrap(), home.to_str().unwrap()]);
            let old = run(&remote, &["rev-parse", "HEAD"]);
            run(&remote, &["commit", "-q", "--allow-empty", "-m", "c1"]);
            let new = run(&remote, &["rev-parse", "HEAD"]);
            let soon = || Some(Instant::now() + Duration::from_secs(60));
            assert_eq!(start_from(&home, None).unwrap().unwrap().sha, old, "nothing is fetched unasked");
            let got = start_from(&home, soon()).unwrap().unwrap();
            assert_eq!((got.sha.as_str(), got.branch(), got.short()), (new.as_str(), branch, format!("origin/{branch}").as_str()));
            run(&home, &["remote", "set-url", "origin", "/nowhere.git"]);
            assert!(start_from(&home, soon()).unwrap_err().contains("git fetch refused"));
        }
        // Main tracks a remote of another name, and an old origin/main was left behind when it was renamed.
        let (remote, home) = (root.join("main"), root.join("renamed"));
        run(&root, &["clone", "-q", "-o", "github", remote.to_str().unwrap(), home.to_str().unwrap()]);
        run(&home, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
        run(&remote, &["commit", "-q", "--allow-empty", "-m", "c2"]);
        let got = start_from(&home, Some(Instant::now() + Duration::from_secs(60))).unwrap().unwrap();
        assert_eq!((got.sha, got.name.as_str()), (run(&remote, &["rev-parse", "HEAD"]), "refs/remotes/github/main"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn start_from_caches_tracked_remote_across_warm_calls_and_invalidates_on_config_change() {
        let rchar_now = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok())
                .unwrap()
        };
        let root = std::env::temp_dir().join(format!("trunk-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (remote, home) = (root.join("remote"), root.join("home"));
        std::fs::create_dir_all(&remote).unwrap();
        run(&remote, &["init", "-q", "-b", "main"]);
        run(&remote, &["commit", "-q", "--allow-empty", "-m", "c0"]);
        let sha0 = run(&remote, &["rev-parse", "HEAD"]);
        run(&root, &["clone", "-q", remote.to_str().unwrap(), home.to_str().unwrap()]);
        run(&home, &["commit", "-q", "--allow-empty", "-m", "c1"]);
        let sha1 = run(&home, &["rev-parse", "HEAD"]);
        run(&home, &["update-ref", "refs/remotes/github/main", &sha1]);

        // Pad .git/config to >256 KiB (simulating a repo with thousands of branch sections).
        let config_path = home.join(".git/config");
        let mut cfg = std::fs::read_to_string(&config_path).unwrap();
        for i in 0..3500 {
            cfg.push_str(&format!("[branch \"lane/pad-{i:04}\"]\n\tfableaseholder = seat-a\n\tfableaseends = 2026-12-30T00:00:00Z\n"));
        }
        std::fs::write(&config_path, &cfg).unwrap();
        assert!(std::fs::metadata(&config_path).unwrap().len() > 256 * 1024);

        // Settle past RACY_S without sleeping.
        let _settled1 = crate::time::advance_test_clock(Duration::from_secs(10));

        let cold = start_from(&home, None).unwrap().unwrap();
        assert_eq!((cold.sha.as_str(), cold.name.as_str()), (sha0.as_str(), "refs/remotes/origin/main"));

        let before = rchar_now();
        for _ in 0..20 {
            let warm = start_from(&home, None).unwrap().unwrap();
            assert_eq!(warm, cold);
        }
        let warm_rchar = rchar_now().saturating_sub(before);
        assert!(
            warm_rchar < 64 * 1024,
            "20 warm start_from(repo, None) calls read {warm_rchar} B across >256 KiB .git/config (expected < 64 KiB)"
        );

        // Mutate branch.main.remote -> github (inside racy window first, then settled).
        drop(_settled1);
        let updated = cfg.replace("\tremote = origin\n", "\tremote = github\n");
        std::fs::write(&config_path, &updated).unwrap();
        let after_racy = start_from(&home, None).unwrap().unwrap();
        assert_eq!((after_racy.sha.as_str(), after_racy.name.as_str()), (sha1.as_str(), "refs/remotes/github/main"));

        let _settled2 = crate::time::advance_test_clock(Duration::from_secs(10));
        let after_settled = start_from(&home, None).unwrap().unwrap();
        assert_eq!((after_settled.sha.as_str(), after_settled.name.as_str()), (sha1.as_str(), "refs/remotes/github/main"));

        // Symlinked .git/config must never serve a cached tracked remote; falls back to origin.
        let target = root.join("symlink-target-config");
        std::fs::write(&target, &updated).unwrap();
        std::fs::remove_file(&config_path).unwrap();
        std::os::unix::fs::symlink(&target, &config_path).unwrap();
        let after_symlink = start_from(&home, None).unwrap().unwrap();
        assert_eq!((after_symlink.sha.as_str(), after_symlink.name.as_str()), (sha0.as_str(), "refs/remotes/origin/main"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
