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
