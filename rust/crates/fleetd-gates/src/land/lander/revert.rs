
use super::{
    announce_exit, declared, git, now, pinned_push, project_root, push_url, py_repr, round, station_key,
    trunk_declaration, Answer, Lander, Stop, GEN, RC_OK, RC_REFUSED, VERSION,
};
use git::short;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::{Duration, Instant};

const NO_UPKEEP: [&str; 4] = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"];

/// One revert asked of the service.
pub struct Revert<'a> {
    /// The caller's working directory, or --repo DIR resolved against it.
    pub where_: &'a Path,
    /// The landed commit as the caller named it: a full or short sha, a branch, a tag.
    pub token: &'a str,
    pub because: Option<&'a str>,
    pub apply: bool,
    pub json: bool,
    pub seat: Option<&'a str>,
}

impl Lander {
    pub fn revert(&self, req: &Revert<'_>) -> Answer {
        let began = Instant::now();
        let mut out = Answer::default();
        let where_ = super::normpath(req.where_);
        let root = project_root(&where_);
        let mut row = Map::new();
        for (k, v) in [
            ("v", json!(VERSION)),
            ("gen", json!(GEN)),
            ("kind", json!("revert")),
            ("ts", json!(now())),
            ("repo", json!(root.to_string_lossy())),
            ("apply", json!(req.apply)),
            ("phases", json!({})),
            ("reverts", json!(req.token)),
        ] {
            row.insert(k.into(), v);
        }
        let because = req.because.filter(|b| !b.is_empty());
        if let Some(b) = because {
            row.insert("because".into(), json!(b));
        }
        if let Err(stop) = self.revert_run(&where_, &root, req, because, &mut row, &mut out.notes) {
            if row.contains_key("pushed") {
                row.insert("outcome".into(), json!("reverted"));
                row.insert("after_push_error".into(), json!(stop.why));
            } else {
                row.insert("outcome".into(), json!(format!("refused:{}", stop.stage)));
                row.insert("why".into(), json!(stop.why));
                out.notes.push(if stop.stage == "infra" {
                    format!("fleet land: REFUSED (infra) — {}", stop.why)
                } else {
                    stop.said()
                });
                row.insert("constructive_refusal".into(), stop.witness);
            }
        }
        let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("").to_owned();
        if outcome != "dry-run" {
            row.insert("wall_s".into(), json!(round(began.elapsed().as_secs_f64(), 1)));
            if let Err(e) = self.record(&root, &row) {
                out.notes.push(format!("fleet land: the land record did not write: {e}"));
            }
        }
        if req.json {
            out.lines.push(fleetd_infra::pyjson::dumps_value(&Value::Object(row), None, true));
        }
        out.rc = if matches!(outcome.as_str(), "reverted" | "dry-run") { RC_OK } else { RC_REFUSED };
        if out.rc != RC_OK {
            out.notes.push(announce_exit(out.rc, "fleet land"));
        }
        out
    }

    fn revert_run(
        &self,
        where_: &Path,
        root: &Path,
        req: &Revert<'_>,
        because: Option<&str>,
        row: &mut Map<String, Value>,
        say: &mut Vec<String>,
    ) -> Result<(), Stop> {
        self.refuse_own_driver(where_)?;
        let s = self.settings();
        let reference = trunk_ref(root, s.git_timeout).map_err(|why| Stop::new("trunk", why))?;
        let (remote, branch) = split_ref(&reference);
        let resolved_url = remote.and_then(|r| push_url(root, r, s.git_timeout));
        // An applied revert holds its destination's turn from the trunk read to the push: what it read is what it pushes over.
        let station = if req.apply {
            let key = match (remote, &resolved_url) {
                (Some(_), Some(url)) => station_key(root, url, branch),
                (Some(r), None) => format!("{r}\0{branch}"),
                (None, _) => station_key(root, &root.to_string_lossy(), branch),
            };
            Some(self.station(&key))
        } else {
            None
        };
        let _turn = station.as_ref().map(|st| st.turn.lock().unwrap_or_else(|p| p.into_inner()));
        if let Some(r) = remote {
            fetch(root, r, branch, &reference, s.push_timeout).map_err(|why| Stop::new("trunk", why))?;
        }
        let tip = must(where_, "revert", &["rev-parse", "--verify", "-q", &format!("{reference}^{{commit}}")], &s)
            .map_err(|stop| Stop::new("trunk", stop.why))?;
        // The push goes to the one push destination, and only over the head the revert is made on: that destination
        // must hold exactly the fetched tip now (a pushurl that is not the fetch url, or a move since the fetch, refuses).
        let destination = match remote {
            Some(r) => {
                let url = resolved_url
                    .ok_or_else(|| Stop::new("trunk", format!("remote outcome UNKNOWN: {r} has no single readable push destination")))?;
                if req.apply {
                    let head = self.destination_head(root, r, branch, &url, say)?;
                    if head != tip {
                        return Err(Stop::new(
                            "trunk",
                            format!(
                                "the push destination of {reference} holds {}, not the fetched tip {}; nothing was reverted",
                                short(&head),
                                short(&tip)
                            ),
                        ));
                    }
                }
                Some(url)
            }
            None => None,
        };
        row.insert("trunk".into(), json!(reference));
        row.insert("tip".into(), json!(tip));
        let full = resolve(where_, req.token, s.git_timeout).map_err(|why| Stop::new("revert", why))?;
        row.insert("reverts".into(), json!(full));
        // THE HARD RULE: a commit the trunk does not hold cannot be undone by a revert on it. Asked before the parent is read,
        // so a commit with no parent on the trunk refuses here, not at a git step that cannot name it.
        if git::run(where_, &["merge-base", "--is-ancestor", &full, &tip], s.git_timeout, &[]).code != 0 {
            return Err(Stop::new(
                "revert",
                format!(
                    "{} is not on the trunk {} ({reference}): a revert of a commit main never held undoes nothing and rewrites shared history; name a landed sha",
                    short(&full),
                    short(&tip)
                ),
            ));
        }
        let parent = must(where_, "revert", &["rev-parse", "--verify", "-q", &format!("{full}^")], &s)?;
        row.insert("parent".into(), json!(parent));
        let Some(because) = because else {
            return Err(Stop::new(
                "revert",
                "name why this land is undone with --because TEXT: the row records it, and a revert with no reason is unauditable",
            ));
        };
        let head: String = because.split(PY_LINE_BREAKS).next().unwrap_or("").chars().take(200).collect();
        let message = format!(
            "revert: {head}\n\nfleet land revert undoes land {} on {reference}: {because}.\n\nThis reverts commit {full}.\n",
            subject(where_, &full, s.git_timeout)
        );
        let identity = super::commit_identity(where_, req.seat, s.git_timeout);
        let new = revert_commit(where_, &parent, &full, &tip, &message, &identity, s.git_timeout)?;
        row.insert("revert".into(), json!(new));
        if !req.apply {
            row.insert("outcome".into(), json!("dry-run"));
            say.push(format!(
                "fleet land dry run: would push revert {} of {} to {reference} ({}) and record it",
                short(&new),
                short(&full),
                short(&tip)
            ));
            return Ok(());
        }
        let refused = match &destination {
            Some(url) => {
                let spec = format!("{new}:refs/heads/{branch}");
                let pushed = pinned_push(where_, url, &spec, &[], req.seat, false, s.push_queue.max(s.push_timeout), s.push_timeout);
                if let Some(clock) = pushed.expired {
                    let which = match clock {
                        git::Expired::Queue => "land.run.push_queue_s",
                        git::Expired::Wall => "land.run.push_timeout_s",
                    };
                    return Err(Stop::new(
                        "infra",
                        format!("git push of revert {} timed out ({which}); whether {reference} moved is UNKNOWN", short(&new)),
                    ));
                }
                (pushed.code != 0).then(|| last_line(&pushed.lines.join("\n"), pushed.code))
            }
            // A trunk this repository keeps local moves only from the tip the revert was made on.
            None => {
                let ran = git::run(where_, &["update-ref", &reference, &new, &tip], s.git_timeout, &[]);
                (!ran.ok()).then(|| last_line(if ran.err.trim().is_empty() { &ran.out } else { &ran.err }, ran.code))
            }
        };
        if let Some(refused) = refused {
            return Err(Stop::new(
                "push",
                format!(
                    "{refused}: nothing was reverted on the trunk (it did not move); a trunk that moved under the revert is refused, never force-pushed"
                ),
            ));
        }
        row.insert("outcome".into(), json!("reverted"));
        row.insert("pushed".into(), json!(new));
        row.insert("pushed_ts".into(), json!(now()));
        say.push(format!("fleet land: REVERTED {} as {} on {reference} (base {})", short(&full), short(&new), short(&tip)));
        if let Some(r) = remote {
            // The tracking ref follows the push, so the next read of the trunk here is the revert's.
            fetch(root, r, branch, &reference, s.push_timeout)
                .map_err(|why| Stop::new("push", format!("the revert is on {reference}, but its tracking ref did not refresh: {why}")))?;
        }
        let t = Instant::now();
        let (_, said) = super::shared_ff::fast_forward(
            root,
            branch,
            &new,
            super::shared_ff::follow_detached(&self.fleet_home),
            s.git_timeout,
        );
        Self::phase(row, "shared_ff", t, ());
        say.push(format!("shared-ff: {said}"));
        Ok(())
    }
}

/// Python's str.splitlines separators: the reason's first line ends at any of them.
const PY_LINE_BREAKS: [char; 10] =
    ['\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'];

pub(crate) fn trunk_ref(top: &Path, bound: Duration) -> Result<String, String> {
    match declared(top) {
        None => Err("the repository's trunk declaration does not read".into()),
        Some(false) => Ok(undeclared_trunk(top, bound)),
        Some(true) => {
            let (remote, branch) = trunk_declaration(top)?;
            Ok(if remote == "." { format!("refs/heads/{branch}") } else { format!("refs/remotes/{remote}/{branch}") })
        }
    }
}

fn undeclared_trunk(top: &Path, bound: Duration) -> String {
    let reads = |args: &[&str]| git::py_strip(&git::run(top, args, bound, &[]).out).to_owned();
    let (main, candidates) = if reads(&["remote"]).split_whitespace().any(|r| r == "origin") {
        let head = reads(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
        ("refs/remotes/origin/main", vec!["refs/remotes/origin/main".to_owned(), head, "refs/remotes/origin/master".to_owned()])
    } else {
        ("refs/heads/main", vec!["refs/heads/main".to_owned(), "refs/heads/master".to_owned()])
    };
    candidates
        .into_iter()
        .find(|r| !r.is_empty() && !reads(&["rev-parse", "--verify", "-q", &format!("{r}^{{commit}}")]).is_empty())
        .unwrap_or_else(|| main.to_owned())
}

/// A trunk ref's remote and branch: `refs/remotes/R/B` is (Some(R), B), a local `refs/heads/B` is (None, B).
pub(crate) fn split_ref(reference: &str) -> (Option<&str>, &str) {
    if let Some(rest) = reference.strip_prefix("refs/remotes/") {
        if let Some((remote, branch)) = rest.split_once('/') {
            return (Some(remote), branch);
        }
    }
    (None, reference.strip_prefix("refs/heads/").unwrap_or(reference))
}

pub(crate) fn fetch(root: &Path, remote: &str, branch: &str, reference: &str, bound: Duration) -> Result<(), String> {
    let spec = format!("+refs/heads/{branch}:{reference}");
    let mut args: Vec<&str> = NO_UPKEEP.to_vec();
    args.extend(["fetch", "--quiet", remote, &spec]);
    let ran = git::run(root, &args, bound, &[]);
    if ran.ok() {
        return Ok(());
    }
    let err: String = ran.err.trim().chars().take(200).collect();
    Err(format!("git fetch --quiet: {err}"))
}

fn must(where_: &Path, stage: &'static str, args: &[&str], s: &super::Settings) -> Result<String, Stop> {
    let ran = git::run(where_, args, s.git_timeout, &[]);
    if !ran.ok() {
        return Err(Stop::new(stage, format!("git {} failed: {}", args[..2.min(args.len())].join(" "), ran.said(s.said_chars))));
    }
    Ok(git::py_strip(&ran.out).to_owned())
}

fn resolve(where_: &Path, token: &str, bound: Duration) -> Result<String, String> {
    let clean = git::py_strip(token);
    if clean.is_empty() {
        return Err("name the landed commit to revert (a sha or a lane)".into());
    }
    let none = || format!("{} names no commit in {}", py_repr(token), where_.display());
    if clean.starts_with('-') || clean.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return Err(none());
    }
    let ran = git::run(where_, &["rev-parse", "--verify", "-q", &format!("{clean}^{{commit}}")], bound, &[]);
    let out = git::py_strip(&ran.out);
    if !ran.ok() || !git::is_oid(out) {
        return Err(none());
    }
    Ok(out.to_owned())
}

fn subject(where_: &Path, sha: &str, bound: Duration) -> String {
    let ran = git::run(where_, &["log", "-1", "--format=%s", sha], bound, &[]);
    let got = git::py_strip(&ran.out);
    if got.is_empty() { short(sha).to_owned() } else { got.to_owned() }
}

#[allow(clippy::too_many_arguments)]
fn revert_commit(
    where_: &Path,
    before: &str,
    culprit: &str,
    onto: &str,
    message: &str,
    identity: &[(&'static str, String)],
    bound: Duration,
) -> Result<String, Stop> {
    let merged = git::run(
        where_,
        &["merge-tree", "--write-tree", "--no-messages", "--name-only", "--merge-base", culprit, onto, before],
        bound,
        &[],
    );
    if merged.code == 1 {
        let files: String = merged.out.split_whitespace().skip(1).collect::<Vec<_>>().join(" ").chars().take(300).collect();
        return Err(Stop::new("revert", format!("the revert conflicts with main {}: {files}", short(onto))));
    }
    let cut = |text: &str| text.trim().chars().take(200).collect::<String>();
    if !merged.ok() {
        return Err(Stop::new("infra", format!("git merge-tree: {}", cut(&merged.err))));
    }
    let tree = merged.out.split_whitespace().next().unwrap_or("");
    let env: Vec<(&str, &str)> = identity.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let made = git::run_input(where_, &["commit-tree", tree, "-p", onto, "-F", "-"], bound, &env, Some(message.as_bytes()));
    let sha = git::py_strip(&made.out);
    if !made.ok() || !git::is_oid(sha) {
        return Err(Stop::new("infra", format!("git commit-tree: {}", cut(&made.err))));
    }
    Ok(sha.to_owned())
}

/// The last line git said, at most 300 characters, else its exit.
fn last_line(text: &str, code: i32) -> String {
    text.trim().lines().last().map(|l| l.chars().take(300).collect()).unwrap_or_else(|| format!("exit {code}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} did not start: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn revert_apply_emits_shared_ff_left_when_shared_checkout_not_on_main() {
        let root = std::env::temp_dir().join(format!("revert-shared-ff-off-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let bare = root.join("origin.git");
        let work = root.join("work");
        let fleet = root.join("fleet");
        let fab = root.join("fab");
        fs::create_dir_all(&fleet).unwrap();
        fs::create_dir_all(&fab).unwrap();

        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&root, &["init", "-q", "-b", "main", "work"]);
        fs::write(work.join("sample.txt"), "sample\n").unwrap();
        git(&work, &["add", "sample.txt"]);
        git(&work, &["commit", "-qm", "sample"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&work, &["push", "-q", "origin", "main"]);
        fs::write(work.join("bad.txt"), "bad\n").unwrap();
        git(&work, &["add", "bad.txt"]);
        git(&work, &["commit", "-qm", "bad"]);
        git(&work, &["tag", "bad"]);
        git(&work, &["push", "-q", "origin", "main"]);
        git(&work, &["fetch", "-q", "origin"]);
        git(&work, &["checkout", "-q", "-b", "lane/x"]);

        let lander = Lander::new(&fleet, &fab);
        let ans = lander.revert(&Revert {
            where_: &work,
            token: "bad",
            because: Some("bad broke main"),
            apply: true,
            json: true,
            seat: Some("test-seat"),
        });
        assert_eq!(ans.rc, RC_OK, "notes={:#?}", ans.notes);
        let want_ff = format!("shared-ff: left: the shared checkout {} is not on main", work.display());
        assert!(ans.notes.iter().any(|n| n == &want_ff), "missing {want_ff:?} in {:#?}", ans.notes);
        let row: Value = serde_json::from_str(&ans.lines.join("\n")).unwrap();
        assert!(row.pointer("/phases/shared_ff").and_then(Value::as_f64).is_some(), "missing phases.shared_ff in {row}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn revert_apply_from_worktree_fast_forwards_clean_shared_main() {
        let root = std::env::temp_dir().join(format!("revert-shared-ff-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let bare = root.join("origin.git");
        let work = root.join("work");
        let wt = root.join("wt-lane");
        let fleet = root.join("fleet");
        let fab = root.join("fab");
        fs::create_dir_all(&fleet).unwrap();
        fs::create_dir_all(&fab).unwrap();

        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        git(&root, &["init", "-q", "-b", "main", "work"]);
        fs::write(work.join("sample.txt"), "sample\n").unwrap();
        git(&work, &["add", "sample.txt"]);
        git(&work, &["commit", "-qm", "sample"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&work, &["push", "-q", "origin", "main"]);
        fs::write(work.join("bad.txt"), "bad\n").unwrap();
        git(&work, &["add", "bad.txt"]);
        git(&work, &["commit", "-qm", "bad"]);
        git(&work, &["tag", "bad"]);
        git(&work, &["push", "-q", "origin", "main"]);
        git(&work, &["fetch", "-q", "origin"]);
        git(&work, &["worktree", "add", "-q", "-b", "lane/revert-caller", wt.to_str().unwrap(), "main"]);

        let lander = Lander::new(&fleet, &fab);
        let ans = lander.revert(&Revert {
            where_: &wt,
            token: "bad",
            because: Some("bad broke main"),
            apply: true,
            json: true,
            seat: Some("test-seat"),
        });
        assert_eq!(ans.rc, RC_OK, "notes={:#?}", ans.notes);
        let row: Value = serde_json::from_str(&ans.lines.join("\n")).unwrap();
        let revert_sha = row["revert"].as_str().unwrap();
        let want_ff = format!("shared-ff: fast-forwarded {} to {}", work.display(), &revert_sha[..12]);
        assert!(ans.notes.iter().any(|n| n == &want_ff), "missing {want_ff:?} in {:#?}", ans.notes);
        assert_eq!(git(&work, &["rev-parse", "HEAD"]), revert_sha);
        assert!(!work.join("bad.txt").exists(), "bad.txt should be gone after ff to revert");
        let _ = fs::remove_dir_all(&root);
    }
}
