use super::*;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} in {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A fresh repo with one committed file, in a directory no other test shares.
struct Repo {
    dir: PathBuf,
    file: PathBuf,
}

impl Repo {
    fn new() -> Repo {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("seathome-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        let file = dir.join("a.txt");
        std::fs::write(&file, b"aaaa\n").unwrap();
        // Older than the index its commit writes, so the entry is never racy.
        let old = SystemTime::now() - Duration::from_secs(2);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(old).unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "i"]);
        Repo { dir, file }
    }
    fn dirt(&self) -> Option<bool> {
        let got = status(&self.dir);
        assert!(got.why.is_none(), "status gave a why: {:?}", got.why);
        got.dirty
    }
}

#[test]
fn a_clean_home_is_clean() {
    assert_eq!(Repo::new().dirt(), Some(false));
}

#[test]
fn a_modified_tracked_file_is_dirty() {
    let repo = Repo::new();
    std::fs::write(&repo.file, b"bbbb\n").unwrap();
    assert_eq!(repo.dirt(), Some(true));
}

#[test]
fn an_untracked_file_is_dirty() {
    let repo = Repo::new();
    std::fs::write(repo.dir.join("new.txt"), b"n\n").unwrap();
    assert_eq!(repo.dirt(), Some(true));
}

#[test]
fn a_staged_addition_is_dirty() {
    let repo = Repo::new();
    std::fs::write(repo.dir.join("new.txt"), b"n\n").unwrap();
    git(&repo.dir, &["add", "new.txt"]);
    assert_eq!(repo.dirt(), Some(true));
}

#[test]
fn a_metadata_only_touch_is_clean() {
    let repo = Repo::new();
    // chmod bumps ctime without touching content: the stat walk alone clears it.
    Command::new("chmod").args(["644"]).arg(&repo.file).status().unwrap();
    assert_eq!(repo.dirt(), Some(false));
}

#[test]
fn a_same_size_edit_that_kept_its_mtime_is_the_miss_trustctime_accepts() {
    let repo = Repo::new();
    // ctime is kept to the second unless need be: the edit must land in a later one to differ at all, and the
    // next second always comes.
    let added = SystemTime::now();
    crate::testwait::until("a later wall-clock second for the edit's ctime", || {
        added.elapsed().unwrap().as_secs() >= 1
    });
    let kept = std::fs::metadata(&repo.file).unwrap().modified().unwrap();
    std::fs::write(&repo.file, b"bbbb\n").unwrap();
    std::fs::File::options().write(true).open(&repo.file).unwrap().set_modified(kept).unwrap();
    assert_eq!(repo.dirt(), Some(false));
}


/// A repo whose trunk one commit ahead of HEAD: `behind` reads 1, HEAD detached (the `branch` three-state's
/// detached arm on the snapshot's wire).
struct Ahead {
    repo: Repo,
    c2: String,
}

fn ahead() -> Ahead {
    let repo = Repo::new();
    std::fs::write(repo.dir.join("b.txt"), b"bbbb\n").unwrap();
    git(&repo.dir, &["add", "b.txt"]);
    git(&repo.dir, &["commit", "-q", "-m", "two"]);
    let c2 = git(&repo.dir, &["rev-parse", "HEAD"]);
    git(&repo.dir, &["checkout", "-q", "--detach", "HEAD~1"]);
    git(&repo.dir, &["update-ref", "refs/remotes/origin/main", c2.trim()]);
    Ahead { repo, c2: c2.trim().to_owned() }
}

fn snap_at(global: &Path) -> Snap {
    Snap { file: global.join(".state").join(SNAP_NAME), inner: Mutex::new(SnapInner::default()) }
}

fn unique_dir(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("seathome-snap-{}-{}-{}", tag, std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_snapshot_round_trip_serves_the_same_answer_to_a_restarted_read() {
    let ahead = ahead();
    let global = unique_dir("rt");
    let path = ahead.repo.dir.clone();
    let ttl = Duration::from_secs(TTL_DEFAULT_S);

    let first = Homes::default();
    let snap = snap_at(&global);
    let told = cached_in(&first, &path, ttl, Some(&snap));
    assert_eq!(told.behind, Some(1), "the fixture's trunk is one ahead: {told:?}");
    assert!(snap.file.is_file(), "a fresh read writes the snapshot");
    assert_eq!(told.branch, Some(None), "detached HEAD survives as its own state");

    // A new process: an empty cache map and a snapshot handle that has not loaded yet.
    let second = Homes::default();
    let snap2 = snap_at(&global);
    let again = cached_in(&second, &path, ttl, Some(&snap2));
    assert_eq!(again.behind, told.behind);
    assert_eq!(again.branch, told.branch);
    assert_eq!(again.dirty, told.dirty);
    assert_eq!(again.head, told.head);
    assert_eq!(again.base.as_deref(), Some(ahead.c2.as_str()), "the trunk it counted against survives too");
}

#[test]
fn a_moved_trunk_recounts_behind_from_a_snapshot() {
    let ahead = ahead();
    let global = unique_dir("trunk");
    let path = ahead.repo.dir.clone();
    let ttl = Duration::from_secs(TTL_DEFAULT_S);

    let first = Homes::default();
    let snap = snap_at(&global);
    assert_eq!(cached_in(&first, &path, ttl, Some(&snap)).behind, Some(1));

    // The home's stamp does not see refs/remotes/*: the trunk moves under it, and the kept count must not.
    let head = git(&path, &["rev-parse", "HEAD"]);
    git(&path, &["update-ref", "refs/remotes/origin/main", head.trim()]);

    let second = Homes::default();
    let snap2 = snap_at(&global);
    let told = cached_in(&second, &path, ttl, Some(&snap2));
    assert_eq!(told.behind, Some(0), "the trunk now names HEAD's own commit: {told:?}");
}

#[test]
fn a_moved_stamp_re_reads_the_home_from_a_snapshot() {
    let ahead = ahead();
    let global = unique_dir("stamp");
    let path = ahead.repo.dir.clone();
    let ttl = Duration::from_secs(TTL_DEFAULT_S);

    let first = Homes::default();
    let snap = snap_at(&global);
    let told = cached_in(&first, &path, ttl, Some(&snap));
    let old_head = told.head.clone().expect("a committed home has a HEAD");

    git(&path, &["commit", "-q", "--allow-empty", "-m", "three"]);

    let second = Homes::default();
    let snap2 = snap_at(&global);
    let told = cached_in(&second, &path, ttl, Some(&snap2));
    assert_ne!(told.head.as_deref(), Some(old_head.as_str()), "the moved stamp re-read HEAD: {told:?}");
}

#[test]
fn warm_all_asks_many_homes_beside_each_other_and_answers_each() {
    let repos: Vec<Ahead> = (0..6).map(|_| ahead()).collect();
    let paths: Vec<PathBuf> = repos.iter().map(|a| a.repo.dir.clone()).collect();

    warm_all(None, &paths);
    assert!(warm_peak() >= 2, "the homes' reads must overlap, not queue: peak was {}", warm_peak());
    for path in &paths {
        let told = cached(path, Duration::from_secs(TTL_DEFAULT_S), None);
        assert_eq!(told.behind, Some(1), "{}: {told:?}", path.display());
        assert_eq!(told.branch, Some(None), "{}: {told:?}", path.display());
        assert!(told.why.is_none(), "{}: {told:?}", path.display());
    }
}

#[test]
fn a_torn_or_foreign_snapshot_reads_cold() {
    let ahead = ahead();
    let global = unique_dir("torn");
    let path = ahead.repo.dir.clone();
    let ttl = Duration::from_secs(TTL_DEFAULT_S);
    std::fs::create_dir_all(global.join(".state")).unwrap();
    std::fs::write(global.join(".state").join(SNAP_NAME), b"{\"v\":99,\"homes\":{}}").unwrap();
    std::fs::write(global.join(".state").join(format!(".{SNAP_NAME}.tmp")), b"not json").unwrap();

    let cache = Homes::default();
    let snap = snap_at(&global);
    let told = cached_in(&cache, &path, ttl, Some(&snap));
    assert_eq!(told.behind, Some(1), "a snapshot that does not read is no state: {told:?}");
}
