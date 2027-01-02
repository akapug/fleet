//! The ready release: a folder scripts/package-release wrote (a static Linux x86-64 Fleet, `install` and
//! SHA256SUMS) of a version that stands live, kept as `<estate>/ready/<commit>/` for `contrib/box/up --release`. A
//! settled tick takes one step, after everything else it did, and never waits for the build: at most once in
//! `release.follow.ready_every_s` it submits the live commit's build at fab's background class, and a later tick
//! fetches what came out of it. A folder gets its name only after its `install` names that commit and every
//! checksum held, so none is half written or another version's. The newest [`KEEP`] stay. Nothing here fails a
//! tick; a build that ends without a folder is told to the lead, since the public release is packed the same way.

use crate::release_follower_build::{ready_build, ReadyBuild};
use serde::{Deserialize, Serialize};
use fleetd_infra::crypto::is_full_sha;
use std::path::Path;

pub(crate) const DIR: &str = "ready";
const KEEP: usize = 3;
/// What a ready folder holds, each but the sums themselves under a checksum.
const FILES: [&str; 3] = ["fleet-linux-x86_64.tar.gz", "install", "SHA256SUMS"];

/// The one build asked for last.
#[derive(Debug, Serialize, Deserialize)]
struct Asked {
    sha: String,
    at: u64,
    done: bool,
}

/// -> the tick's words on it, empty when there is nothing to say, and the page that is owed where the build gave no folder.
pub(crate) fn step(every_s: u64, run: &mut dyn FnMut(&[String], &Path) -> (i32, String), repo: &Path, scratch: &Path, estate: &Path, live: &Path, now: u64) -> (String, Option<(String, String)>) {
    let quiet = || (String::new(), None);
    if every_s == 0 {
        return quiet();
    }
    let ready = estate.join(DIR);
    let record = ready.join("asked.json");
    let mut asked: Option<Asked> = fleetd_infra::fs::read_regular(&record).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let due = asked.as_ref().is_none_or(|a| a.done && now >= a.at.saturating_add(every_s));
    if due {
        let live = std::fs::read_link(live).ok();
        let Some(sha) = live.as_deref().and_then(Path::file_name).and_then(|n| n.to_str()).filter(|n| is_full_sha(n)) else { return quiet() };
        if ready.join(sha).is_dir() {
            return quiet();
        }
        asked = Some(Asked { sha: sha.to_owned(), at: now, done: false });
    }
    let Some(mut asked) = asked.filter(|a| !a.done) else { return quiet() };
    let save = |a: &Asked| {
        std::fs::create_dir_all(&ready).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec(a).map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(&record, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
    };
    // Recorded before the submit: a tick that dies replays this key and finds the same job.
    if let Err(e) = save(&asked) {
        return (format!("; ready release: not asked, {}: {e}", record.display()), None);
    }
    let sha = asked.sha.clone();
    let mut stands = false;
    let (ended, said) = match ready_build(run, repo, scratch, &sha, asked.at) {
        ReadyBuild::Running(job) => (false, if due { format!("; ready release: {sha:.12} builds ({job})") } else { String::new() }),
        // Given up after a whole period, so that a key fab will not answer for does not stop every build after it.
        ReadyBuild::Unread(why) => (now >= asked.at.saturating_add(every_s), format!("; ready release: {sha:.12}: {why}")),
        ReadyBuild::Failed(why) => (true, format!("; ready release: none of {sha:.12}, {why}")),
        ReadyBuild::Built(out) => {
            let published = publish(run, &out, &ready, &sha);
            // fetched into scratch/.fab-artifacts/<job>/out
            if let Some(job) = out.parent() {
                let _ = std::fs::remove_dir_all(job);
            }
            match published {
                Ok(()) => {
                    stands = true;
                    (true, format!("; ready release: {}{}", ready.join(&sha).display(), prune(&ready)))
                }
                Err(why) => (true, format!("; ready release: {sha:.12} not published, {why}")),
            }
        }
    };
    if !ended {
        return (said, None);
    }
    asked.done = true;
    let page = (!stands).then(|| {
        (format!("ready-release:{sha}"), format!("no ready release{}. scripts/package-release packs the public release the same way, so that one would fail too: read the job's log and cure it before the next cut", said.trim_start_matches("; ready release")))
    });
    match save(&asked) {
        Ok(()) => (said, page),
        // Not written down: the next tick ends it once more, and pages then.
        Err(e) => (format!("{said}; {}: {e}", record.display()), None),
    }
}

/// `built` becomes `ready/<sha>`, whole or not at all.
fn publish(run: &mut dyn FnMut(&[String], &Path) -> (i32, String), built: &Path, ready: &Path, sha: &str) -> Result<(), String> {
    let part = ready.join(".part");
    let _ = std::fs::remove_dir_all(&part);
    std::fs::create_dir_all(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    for name in FILES {
        std::fs::copy(built.join(name), part.join(name)).map_err(|e| format!("{name}: {e}"))?;
    }
    let read = |name: &str| fleetd_infra::fs::read_regular(&part.join(name)).map_err(|e| format!("{name}: {e}")).map(|b| String::from_utf8_lossy(&b).into_owned());
    let install = read("install")?;
    if !install.lines().any(|l| l == format!("prebuilt_commit='{sha}'")) {
        return Err("its install names another commit".to_owned());
    }
    let sums = read("SHA256SUMS")?;
    if !FILES[..2].iter().all(|f| sums.lines().any(|l| l.split_whitespace().nth(1) == Some(*f))) {
        return Err("SHA256SUMS leaves a file out".to_owned());
    }
    let argv: Vec<String> = ["sha256sum", "--check", "--strict", "--quiet", "SHA256SUMS"].map(str::to_owned).to_vec();
    let (code, text) = run(&argv, &part);
    if code != 0 {
        return Err(format!("a checksum does not hold: {}", text.lines().next().unwrap_or_default()));
    }
    std::fs::rename(&part, ready.join(sha)).map_err(|e| format!("{sha}: {e}"))
}

/// The newest [`KEEP`] stay, by when each was published.
fn prune(ready: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(ready) else { return String::new() };
    let mut kept: Vec<_> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_full_sha))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    kept.sort_by(|a, b| b.cmp(a));
    kept.into_iter()
        .skip(KEEP)
        .filter_map(|(_, p)| std::fs::remove_dir_all(&p).err().map(|e| format!("; {}: {e}", p.display())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn sh(argv: &[String], cwd: &Path) -> (i32, String) {
        let out = Command::new(&argv[0]).args(&argv[1..]).current_dir(cwd).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    fn built(dir: &Path, sha: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(FILES[0]), "programs").unwrap();
        std::fs::write(dir.join("install"), format!("prebuilt_commit='{sha}'\n")).unwrap();
        let out = Command::new("sha256sum").args(&FILES[..2]).current_dir(dir).output().unwrap();
        std::fs::write(dir.join("SHA256SUMS"), out.stdout).unwrap();
    }

    /// danger: release: a release that cannot be packed any more is heard of at the cut, days after the change that broke it.
    #[test]
    fn a_ready_build_that_fails_is_told_to_the_lead_once() {
        let root = std::env::temp_dir().join(format!("ready-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sha = "a".repeat(40);
        std::fs::create_dir_all(root.join(&sha)).unwrap();
        std::os::unix::fs::symlink(&sha, root.join("live")).unwrap();
        let tick = |now: u64, state: &str| {
            let mut fab = |argv: &[String], _: &Path| {
                let text = match argv.iter().position(|a| a == "--key") {
                    Some(at) => serde_json::json!({"job": "job_ab", "project": "p", "key": argv[at + 1], "receipt": {"outcome": "ACCEPTED", "receipt_id": "rcpt_ab", "commit_seq": 1, "job_id": "job_ab"}}),
                    None => serde_json::json!({"job_id": "job_ab", "project_id": "p", "terminal": state != "RUNNING", "state": state}),
                };
                (0, text.to_string())
            };
            step(100, &mut fab, &root, &root, &root, &root.join("live"), now)
        };
        let first = tick(1_000, "RUNNING");
        assert!(first.1.is_none() && first.0.contains("builds"), "{first:?}");
        let (said, page) = tick(1_010, "FAILED");
        let (key, body) = page.expect("the build gave no folder");
        assert!(key.ends_with(&sha) && body.contains("job_ab did not succeed") && said.contains("none of"), "{key} {body}");
        assert_eq!(tick(1_020, "FAILED"), (String::new(), None), "told once");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// danger: release: a half written or another commit's folder is never handed out under a sha; the newest three stay.
    #[test]
    fn a_ready_release_is_whole_and_of_its_commit_or_not_there() {
        let root = std::env::temp_dir().join(format!("ready-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (out, ready) = (root.join("out"), root.join("ready"));
        let sha = "a".repeat(40);
        built(&out, &"b".repeat(40));
        assert!(publish(&mut sh, &out, &ready, &sha).unwrap_err().contains("another commit"));
        built(&out, &sha);
        std::fs::write(out.join(FILES[0]), "half").unwrap();
        assert!(publish(&mut sh, &out, &ready, &sha).unwrap_err().contains("checksum"));
        assert!(!ready.join(&sha).exists());
        for (n, age) in [("1", 40), ("2", 30), ("3", 20), ("4", 10)] {
            let sha = n.repeat(40);
            built(&out, &sha);
            publish(&mut sh, &out, &ready, &sha).unwrap();
            let then = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            std::fs::File::open(ready.join(&sha)).unwrap().set_modified(then).unwrap();
        }
        assert_eq!(prune(&ready), "");
        assert!(!ready.join("1".repeat(40)).exists() && ready.join("4".repeat(40)).join("install").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
