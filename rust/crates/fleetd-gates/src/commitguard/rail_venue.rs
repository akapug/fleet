//! The rail profile's VENUE and TIMING rungs, native (gen3 fab/lane_discipline.py and fab/inflight_gate.py, the rail pre-commit
//! v21's first rungs, snapshot on each rail repository's .fab-scanners shelf). Both judge WHERE and WHEN a commit is built,
//! never its content, so each reads git's own state and the room's admin directory and nothing a writer asserts.
//!
//! LANE DISCIPLINE (gen3 task/2026-08-03): a commit that ORIGINATES work on the shared checkout's base branch, in a repository
//! with lanes cut from it, refuses; a lane worktree, a detached or off-base shared checkout, a root commit, an integration git
//! is replaying (MERGE_HEAD, CHERRY_PICK_HEAD, REVERT_HEAD, SQUASH_MSG, a rebase or sequencer run) and a one-worktree repository
//! are admitted, and so is the integrator's declared commit (FAB_WORK_INTEGRATOR=1). A tree whose admin dir serves ANOTHER
//! room (a cp -a copy of a lane, or a room moved without git worktree move) refuses too. Exit 0 admits, 1 refuses, 2 when the
//! venue cannot be measured (fail closed).
//!
//! IN-FLIGHT GATE: a commit while THIS room's gate runs refuses, read from the room's own marker
//! (<git dir>/.fleet-gate-in-flight and <git dir>/.fleet-gate-in-flight.d/*.json); a marker whose pid is gone, or whose boot
//! id or process start time no longer match, is no gate. Exit 0 or 1.

use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular, shared_target};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::git::Repo;

const LD: &str = "[fab lane-discipline]";
pub const INTEGRATOR_ENV: &str = "FAB_WORK_INTEGRATOR";
pub const LANE_SKIP_ENV: &str = "FAB_LANE_DISCIPLINE_SKIP";
/// git's own records that the commit being built replays content already on another ref (paths under --git-dir).
const INTEGRATION_MARKERS: [(&str, &str); 7] = [("MERGE_HEAD", "a merge (this is the fold door)"), ("SQUASH_MSG", "a squash merge"),
    ("CHERRY_PICK_HEAD", "a cherry-pick"), ("REVERT_HEAD", "a revert"), ("rebase-merge", "a rebase"), ("rebase-apply", "a rebase"),
    ("sequencer", "a sequencer run")];
/// git's file in a linked worktree's admin dir naming the room it serves.
const ROOM_BACKPOINTER: &str = "gitdir";

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Admit(String),
    Refuse(String),
    Unknown(String),
}

fn trimmed(repo: &Repo, args: &[&str]) -> (bool, String) {
    let o = repo.git(args);
    (o.ok(), o.text().trim().to_owned())
}

/// (git dir, common dir), absolute, from one git call.
fn git_dirs(repo: &Repo) -> Option<(String, String)> {
    let (ok, out) = trimmed(repo, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"]);
    let lines: Vec<&str> = out.lines().collect();
    (ok && lines.len() == 2).then(|| (lines[0].trim().to_owned(), lines[1].trim().to_owned()))
}

/// gen3 base_branch (vcs.GitVcs.base_branch): main when the ref exists, else the shared checkout's own HEAD, else main.
pub fn base_branch(repo: &Repo) -> String {
    if repo.git(&["rev-parse", "--verify", "-q", "refs/heads/main"]).ok() {
        return "main".into();
    }
    let shared = git_dirs(repo).map(|(_, c)| format!("--git-dir={c}"));
    let mut args: Vec<&str> = shared.iter().map(String::as_str).collect();
    args.extend(["symbolic-ref", "--short", "HEAD"]);
    let (ok, out) = trimmed(repo, &args);
    if ok && !out.is_empty() { out } else { "main".into() }
}

fn head_branch(repo: &Repo) -> Option<String> {
    let (ok, out) = trimmed(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    (ok && !out.is_empty()).then_some(out)
}

fn integration_in_progress(git_dir: &Path) -> Option<&'static str> {
    INTEGRATION_MARKERS.iter().find(|(name, _)| super::git::exists(&git_dir.join(name))).map(|(_, label)| *label)
}

fn estate_size(repo: &Repo) -> Option<usize> {
    let o = repo.git(&["worktree", "list", "--porcelain"]);
    o.ok().then(|| o.text().lines().filter(|l| l.starts_with("worktree ")).count())
}

fn realpath(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The room a linked worktree's admin dir says it serves (the parent of its gitdir back-pointer), or why it cannot say.
fn room_backpointer(git_dir: &Path) -> Result<PathBuf, String> {
    let path = git_dir.join(ROOM_BACKPOINTER);
    let io_err = |e| format!("{}: {e}", path.display());
    let target = shared_target(&path).map_err(io_err)?;
    let file = open_no_follow(&target, OpenOptions::new().read(true), true).map_err(io_err)?;
    if !file.metadata().map_err(io_err)?.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut text = String::new();
    file.take(4096).read_to_string(&mut text).map_err(io_err)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    let named = if Path::new(text).is_absolute() { PathBuf::from(text) } else { git_dir.join(text) };
    Ok(named.parent().map(Path::to_path_buf).unwrap_or_default())
}

/// The venue case for a linked worktree: (room git names, whether it is there) when this tree is not it.
enum Venue {
    Own,
    Other { room: PathBuf, present: bool },
    Unknown(String),
}

fn venue_case(git_dir: &Path, root: &Path) -> Venue {
    match room_backpointer(git_dir) {
        Err(why) => Venue::Unknown(why),
        Ok(room) if realpath(&room) == realpath(root) => Venue::Own,
        Ok(room) => {
            let present = room.is_dir();
            Venue::Other { room, present }
        }
    }
}

fn venue_sentence(room: &Path, present: bool, this: &Path) -> String {
    let (room, this) = (room.display(), this.display());
    if !present {
        return format!("this work tree at {this} IS the room its git directory serves, but that room has MOVED: git's bookkeeping \
still names {room}, which no longer exists. Something relocated the tree without telling git (`git worktree move` updates the \
bookkeeping, a plain `mv` does not) — run `git worktree repair {this}`, then commit.");
    }
    format!("this work tree at {this} is not the room its git directory serves ({room}). It is a COPY of that room — most often \
`cp -a <room> <scratch>` — and its `.git` file points back at the original, so every write here lands on {room}: the commit \
moves THAT branch's HEAD, its index takes this tree's staging, and the room ends up dirty with a commit no gate and no reviewer \
saw. Commit in {room}, or give a throwaway copy its own repository with `git clone --shared` or `git archive | tar -x` + `git init`.")
}

/// gen3 verdict: ADMIT / REFUSE / UNKNOWN for the commit being built in the work tree at repo.root.
pub fn verdict(repo: &Repo) -> Verdict {
    if repo.var(INTEGRATOR_ENV).as_deref() == Some("1") {
        return Verdict::Admit(format!("{INTEGRATOR_ENV}=1 declares the integrator's own commit"));
    }
    let Some((git_dir, common)) = git_dirs(repo) else {
        return Verdict::Unknown("cannot identify the invoking git directory — the venue is unmeasurable, so this refuses".into());
    };
    let git_dir = PathBuf::from(git_dir);
    if git_dir != Path::new(&common) {
        return match venue_case(&git_dir, &repo.root) {
            Venue::Own => Verdict::Admit("a private lane worktree, which is where work belongs".into()),
            Venue::Unknown(why) => Verdict::Unknown(format!("this admin git dir names no work tree ({why}), so the commit venue cannot be measured")),
            Venue::Other { room, present } => Verdict::Refuse(venue_sentence(&room, present, &repo.root)),
        };
    }
    let base = base_branch(repo);
    let Some(branch) = head_branch(repo) else {
        return Verdict::Admit("the shared checkout is detached — HEAD departure is the reference-transaction guard's law, not this one".into());
    };
    if branch != base {
        return Verdict::Admit(format!("the shared checkout is on '{branch}', not the base branch '{base}'"));
    }
    if !repo.git(&["rev-parse", "--verify", "-q", "HEAD"]).ok() {
        return Verdict::Admit("the repository's root commit — there is no trunk yet".into());
    }
    if let Some(marker) = integration_in_progress(&git_dir) {
        return Verdict::Admit(format!("{marker} is in progress, so this commit replays content that already exists on another ref"));
    }
    match estate_size(repo) {
        None => Verdict::Unknown("cannot read the worktree registry — the estate is unmeasurable, so this refuses".into()),
        Some(n) if n < 2 => Verdict::Admit("this repo has one worktree, so there is no shared checkout and no lane that could inherit the commit".into()),
        Some(n) => Verdict::Refuse(format!("originating work on '{base}' in the shared checkout {}, with {n} rooms cut from it", repo.root.display())),
    }
}

const WHO: &str = "this rung cannot tell WHO you are — every commit in this estate carries one git identity — so it asks WHERE you are \
and WHETHER the content already exists on another ref. rung: fab/lane_discipline.py";

fn origination_lines(base: &str, detail: &str) -> Vec<String> {
    vec![
        format!("REFUSED: {detail}"),
        "move the change into a lane: claim one, copy your edited files into the room it prints, and commit there:".into(),
        "    fab work claim <lane-name> --seat <your-seat-name>".into(),
        "    cp <each edited file> <the room it prints>/<same path>   (then, back here: git checkout -- <each file>)".into(),
        "    cd <the room it prints> && git add <files> && git commit".into(),
        format!("no lane holds this change, so no gate ran on it and no cross-family verdict covers it — a reviewer's own cure is \
welcome, but it belongs off the tip they reviewed: in a room the reviewer holds, or, for a subagent with no room of its own, a \
`fab work clone --scratch <repo> <clone> -- --shared` clone fetched back with `git -C <repo> fetch --no-write-fetch-head <clone> \
<sha>`, named on the verdict; this is the shared checkout's base branch. And that is not the worst of it: every lane cut from \
'{base}' afterwards INHERITS the commit silently. Their diff against origin/{base} shows YOUR change as THEIRS, and because a verdict \
is a statement about a TREE, an APPROVE on their lane covers your commit whether the reviewer noticed it or not. Measured \
2026-08-03, twice."),
        format!("A FOLD IS NOT AFFECTED BY THIS RUNG, and that is deliberate — folds are the one correct path onto '{base}'. `git merge` \
builds its commit through pre-merge-commit and never reaches a pre-commit rung, and a fold that stops on a conflict carries \
MERGE_HEAD, which this rung reads and admits with no env at all."),
        format!("ESCAPE HATCH, for the INTEGRATOR'S OWN direct commits to trunk (a docs fix, an amend of a fold, a rescue) and not for a \
lane in a hurry — the same declaration the ref-transaction guard already takes:  {INTEGRATOR_ENV}=1 git commit ..."),
        format!("one-commit skip for THIS rung alone: {LANE_SKIP_ENV}=1"),
        WHO.into(),
    ]
}

fn venue_lines(room: &Path, present: bool, this: &Path) -> Vec<String> {
    let sentence = venue_sentence(room, present, this);
    let (room, this) = (room.display(), this.display());
    if !present {
        return vec![
            format!("REFUSED: {sentence}"),
            "tell git where the room went, then commit:".into(),
            format!("    git worktree repair {this}"),
            format!("check the estate first — `git worktree list` prints the registry git believes in, and a stale entry there is what \
still names {room}:"),
            format!("    git -C {this} worktree list"),
            format!("one-commit skip for THIS rung alone: {LANE_SKIP_ENV}=1"),
            WHO.into(),
        ];
    }
    vec![
        format!("REFUSED: {sentence}"),
        "commit where the work belongs, not in a copy of it:".into(),
        format!("    cd {room}"),
        "    git add <files> && git commit        # in THAT room, not here".into(),
        "or, if this tree is genuinely its own throwaway copy, give it its own history first — `git init` on a copied .git file \
DOES NOT do that (measured: git leaves the file pointing at the original):".into(),
        "    fab work clone --scratch <repo> <scratch> -- --shared   # a real clone, no .git file".into(),
        "    git archive HEAD | tar -x -C <empty dir> && git init   # or this".into(),
        format!("AND CHECK THE ROOM YOU COPIED before you do anything else: a copy of this kind has been writing to it, so `git -C {room} \
status` and `git -C {room} reflog` may already show an index or HEAD your copy moved — undo it there, because that room's tip is \
what a reviewer reads."),
        format!("one-commit skip for THIS rung alone: {LANE_SKIP_ENV}=1"),
        WHO.into(),
    ]
}

/// `fleetd commit-guard lane-discipline --staged`: 0 admits, 1 refuses, 2 unmeasurable or a usage error.
pub fn lane_discipline(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    if args != ["--staged"] {
        let _ = writeln!(err, "usage: fleetd commit-guard lane-discipline --staged  (run by the fab pre-commit guard; cwd must be inside the repo)");
        return 2;
    }
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{LD} REFUSED: not inside a git work tree — the commit venue cannot be measured");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    match verdict(&repo) {
        Verdict::Admit(_) => 0,
        Verdict::Unknown(detail) => {
            let _ = writeln!(err, "{LD} REFUSED: {detail}");
            let _ = writeln!(err, "{LD} override: {INTEGRATOR_ENV}=1 (integrator) or {LANE_SKIP_ENV}=1 (this rung only)");
            2
        }
        Verdict::Refuse(detail) => {
            let lines = match git_dirs(&repo).filter(|(g, c)| g != c).map(|(g, _)| venue_case(Path::new(&g), &repo.root)) {
                Some(Venue::Other { room, present }) => venue_lines(&room, present, &repo.root),
                _ => origination_lines(&base_branch(&repo), &detail),
            };
            for l in lines {
                let _ = writeln!(err, "{LD} {l}");
            }
            1
        }
    }
}

// ------------------------------------------------------------------------------------------------------------ in-flight gate

const INFLIGHT: &str = ".fleet-gate-in-flight";
const IF: &str = "[fab in-flight-gate]";

fn boot_id() -> Option<String> {
    let (raw, _) = read_no_follow(Path::new("/proc/sys/kernel/random/boot_id"), 128, false).ok()?;
    let boot = std::str::from_utf8(&raw).ok()?.trim();
    (!boot.is_empty()).then(|| boot.to_owned())
}

/// /proc/<pid>/stat field 22 (starttime), split after the LAST ')' so a comm carrying one cannot shift the fields.
fn proc_start(pid: i64) -> Option<String> {
    let (raw, _) = read_no_follow(Path::new(&format!("/proc/{pid}/stat")), 4096, false).ok()?;
    let stat = std::str::from_utf8(&raw).ok()?;
    let tail = stat.rsplit_once(')')?.1;
    tail.split_whitespace().nth(19).map(str::to_owned)
}

/// A marker's owner, when it is still the process that wrote it: pid alive, and (when recorded) the same boot and start time.
fn owner_live(row: &serde_json::Map<String, serde_json::Value>) -> Option<i64> {
    let pid = match row.get("pid") {
        Some(serde_json::Value::Number(n)) => n.as_i64()?,
        Some(serde_json::Value::String(s)) => s.trim().parse().ok()?,
        _ => return None,
    };
    if pid <= 0 {
        return None;
    }
    let text = |v: &serde_json::Value| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string());
    if let Some(boot) = row.get("boot").filter(|v| !v.is_null()) {
        if Some(text(boot)) != boot_id() {
            return None;
        }
    }
    if let Some(start) = row.get("start").filter(|v| !v.is_null()) {
        if Some(text(start)) != proc_start(pid) {
            return None;
        }
    }
    Path::new(&format!("/proc/{pid}")).exists().then_some(pid)
}

/// One marker's JSON object, opened without blocking (a FIFO where a marker belongs must not hang the commit).
fn marker(path: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let raw = shared_target(path).and_then(|target| read_regular(&target)).ok()?;
    match serde_json::from_slice(&raw).ok()? {
        serde_json::Value::Object(m) => Some(m),
        _ => None,
    }
}

/// (pid, ts) of the oldest live gate in this room, or None.
pub fn inflight(repo: &Repo) -> Option<(i64, String)> {
    let (ok, out) = trimmed(repo, &["rev-parse", "--git-dir"]);
    if !ok || out.is_empty() {
        return None;
    }
    let git_dir = if Path::new(&out).is_absolute() { PathBuf::from(out) } else { repo.root.join(out) };
    let mut live = Vec::new();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(git_dir.join(format!("{INFLIGHT}.d"))).into_iter().flatten().flatten()
        .map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    paths.push(git_dir.join(INFLIGHT));
    for p in paths {
        if let Some(row) = marker(&p) {
            if let Some(pid) = owner_live(&row) {
                let ts = row.get("ts").and_then(|v| v.as_str().map(str::to_owned).or_else(|| (!v.is_null()).then(|| v.to_string()))).unwrap_or_default();
                live.push((pid, ts));
            }
        }
    }
    live.into_iter().min_by(|a, b| a.1.cmp(&b.1))
}

/// `fleetd commit-guard in-flight-gate`: 0 when no gate of this room runs, 1 when one does.
pub fn in_flight_gate(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    if !args.is_empty() {
        let _ = writeln!(err, "usage: fleetd commit-guard in-flight-gate");
        return 2;
    }
    let repo = match repo.var("GIT_WORK_TREE") {
        Some(w) => Repo { root: PathBuf::from(w), env: repo.env.clone() },
        None => repo.clone(),
    };
    let Some((pid, ts)) = inflight(&repo) else { return 0 };
    let ts = if ts.is_empty() { "unknown".to_owned() } else { ts };
    let _ = writeln!(err, "{IF} REFUSED: a gate is RUNNING in this room (pid {pid}, started {ts}).");
    let _ = writeln!(err, "{IF} Let it finish, or kill pid {pid} and re-gate after committing. Override for a commit you know is outside the bracket: FAB_INFLIGHT_GATE_SKIP=1");
    let _ = writeln!(err, "{IF} Committing now moves HEAD under that run: the receipt already recorded the OLD head, so it will bracket a moving tree and `gate bind` will REFUSE it. The run is spent either way — this only decides whether you find out now or at land time.");
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_marker_refuses_and_a_dead_one_admits() {
        let d = std::env::temp_dir().join(format!("cg-inflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let ok = std::process::Command::new("git").args(["init", "-q"]).current_dir(&d).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(ok.success());
        let repo = Repo::at(&d);
        assert_eq!(in_flight_gate(&[], &repo, &mut Vec::new()), 0, "no marker, no gate");
        let me = std::process::id() as i64;
        std::fs::write(d.join(".git").join(INFLIGHT), serde_json::json!({"pid": me, "ts": "t1", "boot": boot_id(), "start": proc_start(me)}).to_string()).unwrap();
        let mut err = Vec::new();
        assert_eq!(in_flight_gate(&[], &repo, &mut err), 1);
        let said = String::from_utf8(err).unwrap();
        assert!(said.starts_with(&format!("{IF} REFUSED: a gate is RUNNING in this room (pid {me}, started t1).")), "{said}");
        // The same pid under another boot is a reissued pid, not the gate.
        std::fs::write(d.join(".git").join(INFLIGHT), serde_json::json!({"pid": me, "ts": "t1", "boot": "another-boot"}).to_string()).unwrap();
        assert_eq!(in_flight_gate(&[], &repo, &mut Vec::new()), 0);
        std::fs::write(d.join(".git").join(INFLIGHT), serde_json::json!({"pid": 0}).to_string()).unwrap();
        assert_eq!(in_flight_gate(&[], &repo, &mut Vec::new()), 0);
        let _ = std::fs::remove_dir_all(&d);
    }
}
