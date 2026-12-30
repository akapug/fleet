//! Who fills a project's shared warm folder (`ci.shared_base`): fabd alone, by a job of its own. No other job's output ever stands in one.
//!
//! A filler builds main's newest head with the command here, never a caller's, and with no env of a caller. It runs as every job
//! does, in its own sandbox and its own layer over the folder that stands, and only when it ended clean does the node lay the
//! next folder beside the old one (node_runner _cb_next). At most one is under way for a project's repository on a node.
//! What main is, the project's origin says (`origin` of the setting, read in fab's own mirror of it), never a job's submitter.
//! What it builds is what the jobs of the last day built there: cargo names a unit by the packages asked for together (their
//! features join), so a folder made with other words would hold units nobody reads.

use super::{JobEngine, JobRecord, JobState, StoreSnapshot, SubmitRequest, Value};
use crate::mirror::MirrorConfig;
use crate::project_config::SharedBase;
use crate::requirements::cargo_builds;
use crate::sources::SourceStore;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// Of a job that fills a shared folder: the node it is for. fabd's own word, never a request's.
pub(crate) const FILL_KEY: &str = "shared_fill";
/// Between two looks: each walks the jobs held in memory once.
const LOOK_EVERY_MS: u64 = 60_000;
/// A folder is made anew at most this often, and only when main moved and a job used the node since. So is one tried again that
/// failed: a filler that can lay none here ends before it builds (node_runner _cb_can), and one main breaks ends at that build.
const EVERY_MS: u64 = 3_600_000;
/// After a look that asked git and submitted nothing (main stands where it stood, or no filler was taken): no job is on record of it.
const ASK_AGAIN_MS: u64 = 10 * LOOK_EVERY_MS;
/// How far back on main a commit is looked for that the source store holds: a landing's tests bring each new head there.
const MAIN_BACK: usize = 64;
/// The words a filler builds are those of the jobs this far back, the most used first, and no more of them than this.
const WORDS_FROM_MS: u64 = 24 * 3_600_000;
const WORDS_MAX: usize = 40;
const GIT_WAIT: Duration = Duration::from_secs(5);

/// A filler's wall. It begins no word past the half: what stands then, the most used words, is a folder too, and the next filler goes on.
const FILL_WALL_S: u64 = 3600;
/// Each word is one build. One main cannot answer (a package or a feature it no longer has) is passed over, before it compiles.
const FILL_SH: &str = r#"for d in . rust; do ! grep -qs '^\[workspace' "$d/Cargo.toml" || break; done; cd "$d" || exit
at=$(date +%s)
for b do
  [ $(($(date +%s) - at)) -lt 1800 ] || { echo "fabd: half of its time is over: the next filler builds the rest, from cargo $b on"; break; }
  a=${b#* }; t=; [ "$a" != "$b" ] || a=
  for w in $a; do case "$w" in --release|--tests|--all-targets|--profile=*) ;; *) t="$t $w";; esac; done
  cargo tree --locked --offline --depth 0 $t >/dev/null 2>&1 || { echo "fabd: not on main: cargo $b"; continue; }
  case "$b" in test*) set -- test --no-run;; build*) set -- build;; *) set -- check;; esac
  echo "fabd: cargo $* $a"; cargo "$@" --locked --offline $a || exit
done"#;

/// Project, repository and node.
type Key = (String, String, String);

/// The second word of a packages filler's command; the node runs its own install and none of it (crate::pkg_base).
pub(crate) const PACKAGES_FILL: &str = "fabd-pkg-fill";
/// How far back a job's placement asks for packages, and how long one install input is not asked for again on a node.
const PACKAGES_FROM_MS: u64 = 10 * LOOK_EVERY_MS;
const PACKAGES_AGAIN_MS: u64 = EVERY_MS;

/// Where a project's packages may be asked for: the key, its origin and main's branch.
struct Wanted { key: Key, origin: String, branch: String }

/// Whether this command takes packages away: a base is a mount, which its job can empty but not remove, so it gets none.
/// Of 7,316 pnpm jobs in 7 days, 80 did by their command (`npm ci` 74). One that does it from a script of its own fails there.
pub(crate) fn removes_packages(command: &[String]) -> bool {
    command.join(" ").split([';', '&', '|', '\n']).any(|part| {
        let words: Vec<&str> = part.split_whitespace().collect();
        let named = part.contains("node_modules");
        part.contains("npm ci") || part.contains("pnpm") && words.contains(&"--force") || named && part.contains("-delete")
            || named && words.windows(2).any(|w| w[0] == "rm" && w[1].starts_with('-') && w[1].contains(['r', 'R']))
    })
}

/// Of `git ls-tree -r`: the files an install reads, by blob; None without a pnpm lock file at the top.
fn install_input(tree: &str) -> Option<String> {
    let reads = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        matches!(name, "package.json" | "pnpm-lock.yaml" | "pnpm-workspace.yaml" | ".npmrc" | ".pnpmfile.cjs" | ".pnpmfile.mjs") || name.ends_with(".patch") || path.starts_with("patches/")
    };
    let files: Vec<&str> = tree.lines().filter(|l| l.split_once('\t').is_some_and(|(_, path)| reads(path))).collect();
    files.iter().any(|l| l.ends_with("\tpnpm-lock.yaml")).then(|| files.join("\n"))
}

/// This project's `ci.shared_packages`, where it is on for `host`.
pub(super) fn packages_on(snap: &StoreSnapshot, project: &str, host: &str) -> Option<SharedBase> {
    SharedBase::under(crate::project_config::in_force(snap.projects.get(project)).as_ref(), "shared_packages").ok().flatten().filter(|b| b.on(host))
}

#[derive(Default)]
pub(super) struct Looks { at_ms: u64, not_before: HashMap<Key, u64> }

#[derive(Default)]
struct Seen<'a> { newest_use: u64, commands: Vec<&'a [String]>, fill_ms: u64, fill_tip: String, fill_live: bool }

/// A folder that may be made anew, as the store's record says it: what the jobs there ran, and the commit it was last filled with.
struct Due { key: Key, origin: String, branch: String, fill_tip: String, commands: Vec<Vec<String>> }

/// Whether a job may read a shared folder: a build of a commit, in the sandbox, and with no flag of its own in its env that would
/// make every unit another one (it keeps a warm slot, where its next run finds them).
pub(super) fn takes_shared(env: &BTreeMap<String, String>, extra: &BTreeMap<String, Value>) -> bool {
    !crate::requirements::effective_unsandboxed(extra)
        && !env.keys().any(|k| k.contains("RUSTFLAGS") || k.starts_with("CARGO_PROFILE_") || k.starts_with("CARGO_BUILD_") || k == "RUSTUP_TOOLCHAIN")
}

impl JobEngine {
    pub(super) fn reads_shared(job: &JobRecord) -> bool { Self::builds_rust(job) && job.workdir.is_none() && takes_shared(&job.env, &job.extra) }

    /// Submit the fillers that are due; their job ids. Runs on the watchdog's thread, as `stop_overtaken` does.
    pub(super) fn fill_shared_bases(&self, now: u64) -> Vec<String> {
        self.fill_shared_bases_of(now, || MirrorConfig::from_env_or(&self.config.data_dir))
    }

    fn fill_shared_bases_of(&self, now: u64, mirrors: impl FnOnce() -> Result<MirrorConfig, String>) -> Vec<String> {
        let held: Vec<Key> = match self.fill_looks.lock() {
            Ok(mut looks) if now.saturating_sub(looks.at_ms) >= LOOK_EVERY_MS => {
                looks.at_ms = now;
                looks.not_before.retain(|_, at| *at > now);
                looks.not_before.keys().cloned().collect()
            }
            _ => return Vec::new(),
        };
        if self.is_draining() { return Vec::new(); }
        let (due, wanted, by) = {
            let Ok(guard) = self.lock_store() else { return Vec::new() };
            let snap = guard.snapshot();
            (Self::fills_due(snap, now, &held), Self::packages_wanted(snap, now), snap.principals.values().find(|p| p.active && p.domain_admin).map(|p| p.name.clone()))
        };
        let (false, Some(by)) = (due.is_empty() && wanted.is_empty(), by) else { return Vec::new() };
        // From here on without the store's lock: git, and the reading of a day of commands.
        let mirrors = mirrors();
        // Packages are asked about at every look, never held back ASK_AGAIN_MS: each job on a new lock installs all of it until the
        // node has its base, and fill_packages asks once for one install input.
        let mut filled: Vec<String> = wanted.into_iter().filter_map(|want| {
            let what = format!("{}/{} on {}", want.key.0, want.key.1, want.key.2);
            match mirrors.as_ref().map_err(Clone::clone).and_then(|m| self.fill_packages(&by, want, m, now)) {
                Ok(job) => job,
                Err(why) => { eprintln!("fabd: no filler of the packages of {what}: {why}"); None }
            }
        }).collect();
        filled.extend(due.into_iter().filter_map(|due| {
            if let Ok(mut looks) = self.fill_looks.lock() { looks.not_before.insert(due.key.clone(), now + ASK_AGAIN_MS); }
            let what = format!("{}/{} on {}", due.key.0, due.key.1, due.key.2);
            match mirrors.as_ref().map_err(Clone::clone).and_then(|m| self.submit_fill(&by, due, m)) {
                Ok(job) => job,
                Err(why) => { eprintln!("fabd: no filler of the shared folder of {what}: {why}"); None }
            }
        }));
        filled
    }

    /// Where a job of a project with `ci.shared_packages` was placed lately: that node may hold no base for main's lock
    /// file. A node that holds one answers its filler at once (crate::pkg_base).
    fn packages_wanted(snap: &StoreSnapshot, now: u64) -> Vec<Wanted> {
        let mut wanted: BTreeMap<Key, String> = BTreeMap::new();
        let mut filling: Vec<Key> = Vec::new();
        for job in snap.jobs.values() {
            let key = |host: &str| (job.project.clone(), job.repo.clone(), host.to_owned());
            if job.command.get(1).map(String::as_str) == Some(PACKAGES_FILL) {
                if let Some(host) = job.extra.get(FILL_KEY).and_then(Value::as_str).filter(|_| job.state.is_live()) { filling.push(key(host)); }
                continue;
            }
            let Some(host) = job.assigned_host.as_deref() else { continue };
            if now.saturating_sub(job.created_ms) > PACKAGES_FROM_MS || job.workdir.is_some() || crate::requirements::effective_unsandboxed(&job.extra) { continue; }
            if let Some(base) = packages_on(snap, &job.project, host) { wanted.insert(key(host), base.origin); }
        }
        wanted.into_iter().filter(|(key, _)| !filling.contains(key)).map(|(key, origin)| {
            let branch = Self::main_branch(snap, &key.0, &key.1);
            Wanted { key, origin, branch }
        }).collect()
    }

    fn main_branch(snap: &StoreSnapshot, project: &str, repo: &str) -> String {
        snap.repos.get(&format!("{project}/{repo}")).map_or_else(|| "main".to_owned(), |r| r.default_branch.clone())
    }

    /// Main's newest commit as its origin has it (never a job's word) that the source store holds, and its tree.
    fn main_of(bare: &std::path::Path, mirrors: &MirrorConfig, origin: &str, branch: &str) -> Result<(String, String), String> {
        let main = crate::mirror::newest_of(mirrors, origin, branch, MAIN_BACK)?;
        let mut git = crate::requirements::source_git(bare);
        git.args(["cat-file", "--batch-check=%(objectname)"]);
        let asked: String = main.iter().map(|sha| format!("{sha}^{{tree}}\n")).collect();
        let read = fleetd_infra::child::bounded(&mut git, Some(asked.as_bytes()), GIT_WAIT).map_err(|e| e.to_string())?;
        if !read.ok() { return Err(format!("{} does not read: {}", bare.display(), String::from_utf8_lossy(&read.err).trim())); }
        let trees = String::from_utf8_lossy(&read.out).into_owned();
        main.iter().zip(trees.lines()).find(|(_, tree)| fleetd_infra::crypto::is_full_sha(tree)).map(|(tip, tree)| (tip.clone(), tree.to_owned()))
            .ok_or_else(|| format!("none of the last {} commits of {branch} is in the source store yet", main.len()))
    }

    /// The filler of one wish, unless main's install input was asked for on that node within PACKAGES_AGAIN_MS, or main
    /// holds no pnpm lock file.
    fn fill_packages(&self, by: &str, want: Wanted, mirrors: &MirrorConfig, now: u64) -> Result<Option<String>, String> {
        let (project, repo, host) = &want.key;
        let bare = SourceStore::bare_repo_path(&self.config.data_dir.join("repos"), project, repo).map_err(|e| e.message)?;
        let (tip, tree) = Self::main_of(&bare, mirrors, &want.origin, &want.branch)?;
        let mut git = crate::requirements::source_git(&bare);
        git.args(["ls-tree", "-r", &tip]);
        let read = fleetd_infra::child::bounded(&mut git, None, GIT_WAIT).map_err(|e| e.to_string())?;
        if !read.ok() { return Err(format!("{tip} does not list: {}", String::from_utf8_lossy(&read.err).trim())); }
        let Some(input) = install_input(&String::from_utf8_lossy(&read.out)) else { return Ok(None) };
        {
            let mut asked = self.packages_asked.lock().map_err(|e| e.to_string())?;
            asked.retain(|_, at| now.saturating_sub(*at) < PACKAGES_AGAIN_MS);
            let key = format!("{project}\n{repo}\n{host}\n{input}");
            if asked.contains_key(&key) { return Ok(None); }
            asked.insert(key, now);
        }
        let mut req: SubmitRequest = serde_json::from_value(json!({
            "project": project, "repo": repo, "tip": tip, "command": ["true", PACKAGES_FILL], "kind": "BUILD",
            "min_cores": 1, "max_cores": 4, "pin_host": host, "strict": true, "strict_reason": "prepares the project's packages there", "priority": crate::RESEARCH_PRIORITY,
        })).map_err(|e| e.to_string())?;
        (req.source_bare_dir, req.verified_tree, req.shared_fill) = (Some(bare), Some(tree), Some(host.to_owned()));
        let answer = self.submit_job(by, req).map_err(|e| e.message)?;
        answer["job"].as_str().map(|id| Some(id.to_owned())).ok_or_else(|| "the submit named no job".to_owned())
    }

    /// The filler's job, or None: main stands where the last one read it, or no job said in words what it builds.
    fn submit_fill(&self, by: &str, due: Due, mirrors: &MirrorConfig) -> Result<Option<String>, String> {
        let (project, repo, host) = &due.key;
        let bare = SourceStore::bare_repo_path(&self.config.data_dir.join("repos"), project, repo).map_err(|e| e.message)?;
        let (tip, tree) = Self::main_of(&bare, mirrors, &due.origin, &due.branch)?;
        if tip == due.fill_tip { return Ok(None); }
        let mut words: HashMap<String, u32> = HashMap::new();
        for w in due.commands.iter().flat_map(|c| cargo_builds(c)) { *words.entry(w).or_default() += 1; }
        if words.is_empty() { return Ok(None); }
        let mut words: Vec<_> = words.into_iter().collect();
        words.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let command: Vec<String> = ["sh", "-c", FILL_SH, "fabd-fill"].into_iter().map(str::to_owned).chain(words.into_iter().take(WORDS_MAX).map(|(w, _)| w)).collect();
        let mut req: SubmitRequest = serde_json::from_value(json!({
            "project": project, "repo": repo, "tip": tip, "command": command, "compiler_use": "rust", "kind": "BUILD",
            "min_cores": 1, "timeout_secs": FILL_WALL_S, "pin_host": host, "strict": true, "strict_reason": "fills the project's shared folder there", "priority": crate::RESEARCH_PRIORITY,
        })).map_err(|e| e.to_string())?;
        (req.source_bare_dir, req.verified_tree, req.shared_fill) = (Some(bare), Some(tree), Some(host.clone()));
        let answer = self.submit_job(by, req).map_err(|e| e.message)?;
        answer["job"].as_str().map(|id| Some(id.to_owned())).ok_or_else(|| "the submit named no job".to_owned())
    }

    /// One walk of the jobs held in memory, under the store's lock: nothing here parses a command or starts a process.
    fn fills_due(snap: &StoreSnapshot, now: u64, held: &[Key]) -> Vec<Due> {
        let on: BTreeMap<&str, SharedBase> = snap.projects.iter()
            .filter_map(|(id, p)| Some((id.as_str(), SharedBase::of(crate::project_config::in_force(Some(p)).as_ref()).ok()??))).collect();
        if on.is_empty() { return Vec::new(); }
        // A job that ended well says a folder is used, and with which words. One that failed may never have built.
        let uses = |job: &JobRecord| job.state == JobState::Succeeded && now.saturating_sub(job.created_ms) <= WORDS_FROM_MS && Self::reads_shared(job);
        let mut seen: HashMap<(&str, &str, &str), Seen> = HashMap::new();
        for job in snap.jobs.values() {
            let Some(base) = on.get(job.project.as_str()) else { continue };
            let fill = job.extra.get(FILL_KEY).and_then(Value::as_str);
            // Both fillers carry the node, but a package install never builds a Cargo folder.
            if fill.is_some() && job.command.get(1).map(String::as_str) == Some(PACKAGES_FILL) { continue; }
            let Some(host) = fill.or(job.assigned_host.as_deref()).filter(|h| base.on(h)) else { continue };
            let at = seen.entry((&job.project, &job.repo, host)).or_default();
            if fill.is_some() {
                at.fill_live |= job.state.is_live();
                if job.created_ms >= at.fill_ms {
                    at.fill_ms = job.created_ms;
                    at.fill_tip = job.extra.get("tip").and_then(Value::as_str).unwrap_or_default().to_owned();
                }
            } else if uses(job) {
                at.newest_use = at.newest_use.max(job.created_ms);
                at.commands.push(&job.command);
            }
        }
        let mut due: Vec<Due> = seen.into_iter().filter_map(|((project, repo, host), at)| {
            let key = (project.to_owned(), repo.to_owned(), host.to_owned());
            if at.fill_live || at.newest_use <= at.fill_ms || now.saturating_sub(at.fill_ms) < EVERY_MS || held.contains(&key) { return None; }
            let branch = Self::main_branch(snap, project, repo);
            Some(Due { key, origin: on.get(project)?.origin.clone(), branch, fill_tip: at.fill_tip, commands: at.commands.into_iter().map(<[String]>::to_vec).collect() })
        }).collect();
        due.sort_by(|a, b| a.key.cmp(&b.key));
        due
    }
}

#[cfg(test)]
mod tests {
    use super::super::overtaken_tests::{commits, rig, Commits, Rig, MIN};
    use super::*;
    use crate::engine::now_ms;

    const ORIGIN: &str = "https://example.com/p.git";

    fn ran(c: &Commits, id: &str, min: u64, state: JobState, command: &[&str]) -> JobRecord {
        // Its submitter says a lane's commit is main (job.submit lane_head).
        let mut j = c.waits(id, min, &c.one, &c.one);
        j.extra.insert("lane_head".into(), json!({ "lane": "lane/x", "head": c.one, "trunk": c.two }));
        (j.state, j.assigned_host, j.command) = (state, Some("n".into()), command.iter().map(|w| (*w).to_owned()).collect());
        j.extra.insert("compiler_use".into(), json!("rust"));
        j
    }

    // danger: lost-data: a job's own commit, or a job that is not fabd's own, prepares the packages every later job runs.
    #[test]
    fn fabd_alone_asks_for_a_nodes_packages_once_for_one_install_input() {
        assert_eq!(install_input("100644 blob aa\tsrc/x.ts\n100644 blob bb\tpackage.json"), None, "no lock file, nothing to prepare");
        let input = |schema: &str| install_input(&format!("100644 blob {schema}\tschema.prisma\n100644 blob cc\tpnpm-lock.yaml\n100644 blob dd\tapps/x/package.json"));
        assert_eq!(input("v1"), input("v2"), "a file no install reads is not part of it");
        let cmd = |line: &str| removes_packages(&["bash".to_owned(), "-c".to_owned(), line.to_owned()]);
        assert_eq!([cmd("rm -rf node_modules && pnpm i"), cmd("npm ci"), cmd("pnpm install --force"), cmd("pnpm install && pnpm test"), cmd("rm -rf dist; ls node_modules")], [true, true, true, false, false]);
        let c = commits("pkg-fill");
        let git = |args: &[&str], input: &str| {
            let mut run = std::process::Command::new("git");
            run.arg("--git-dir").arg(&c.bare).args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args);
            let out = fleetd_infra::child::bounded(&mut run, Some(input.as_bytes()), GIT_WAIT).unwrap();
            assert!(out.ok(), "{args:?}");
            String::from_utf8(out.out).unwrap().trim().to_owned()
        };
        let lock = git(&["hash-object", "-w", "--stdin"], "lockfileVersion: '9.0'\n");
        let tree = git(&["mktree"], &format!("100644 blob {lock}\tpnpm-lock.yaml\n"));
        let locked = git(&["commit-tree", &tree, "-m", "locked"], "");
        let r = rig("pkg-fill", vec![ran(&c, "a", 2, JobState::Succeeded, &["pnpm", "test"])]);
        let mirrors = stores(&r, &c, &c.base);
        let look = |now: u64| { *r.engine.fill_looks.lock().unwrap() = Looks::default(); r.engine.fill_shared_bases_of(now, || Ok(mirrors.clone())) };
        let on = json!({ "nodes": ["n"], "origin": ORIGIN });
        set(&r, "shared_packages", &on);
        let now = now_ms();
        assert_eq!(look(now), Vec::<String>::new(), "main holds no lock file");
        // The lock stands on main as the origin has it; what the job ran is not asked.
        let move_main = |to: &str| {
            let held = SourceStore::bare_repo_path(&r.engine.config.data_dir.join("repos"), "p", "repo").unwrap();
            for at in [held, mirrors.root.join(format!("{}.git", crate::mirror::mirror_name(ORIGIN)))] { std::fs::remove_dir_all(at).unwrap(); }
            stores(&r, &c, to);
        };
        move_main(&locked);
        let asked = look(now + LOOK_EVERY_MS);
        assert_eq!(asked.len(), 1);
        let job = r.job(&asked[0]).unwrap();
        assert_eq!((job.command[1].as_str(), job.extra[FILL_KEY].as_str(), job.extra["tip"].as_str(), job.pin_host.as_deref(), job.env.len()), (PACKAGES_FILL, Some("n"), Some(locked.as_str()), Some("n"), 0));
        r.store.lock().unwrap().snapshot_mut().jobs.get_mut(&asked[0]).unwrap().state = JobState::Succeeded;
        assert_eq!(look(now + 2 * LOOK_EVERY_MS), Vec::<String>::new(), "one install input, asked once");
        // Main's lock changed: the next look asks, a minute after the last one.
        let lock = git(&["hash-object", "-w", "--stdin"], "lockfileVersion: '9.0'\nsettings: {}\n");
        let tree = git(&["mktree"], &format!("100644 blob {lock}\tpnpm-lock.yaml\n"));
        let moved = git(&["commit-tree", &tree, "-m", "moved"], "");
        move_main(&moved);
        let next = r.engine.fill_shared_bases_of(now + 3 * LOOK_EVERY_MS, || Ok(mirrors.clone()));
        assert_eq!(next.len(), 1, "the new lock is not waited for");
        r.store.lock().unwrap().snapshot_mut().jobs.remove(&next[0]);
        // A failed filler on a busy node: the looks in between must not push its retry away.
        let later = |min: u64| {
            { let mut guard = r.store.lock().unwrap();
              let jobs = &mut guard.snapshot_mut().jobs;
              jobs.get_mut(&asked[0]).unwrap().state = JobState::Failed;
              jobs.get_mut("a").unwrap().created_ms = now + min * MIN; }
            look(now + min * MIN).len()
        };
        assert_eq!((later(30), later(55), later(65)), (0, 0, 1), "asked again an hour after it was asked");
    }

    /// The project's source store and fab's mirror of its origin, with main at `main`.
    fn stores(r: &Rig, c: &Commits, main: &str) -> MirrorConfig {
        let mirrors = MirrorConfig::for_state_dir(&r.engine.config.data_dir.join("mirrors"));
        let held = SourceStore::bare_repo_path(&r.engine.config.data_dir.join("repos"), "p", "repo").unwrap();
        let mirror = mirrors.root.join(format!("{}.git", crate::mirror::mirror_name(ORIGIN)));
        for at in [&held, &mirror] {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            if !at.exists() { assert!(std::process::Command::new("cp").arg("-a").arg(&c.bare).arg(at).status().unwrap().success()); }
        }
        assert!(crate::requirements::source_git(&mirror).args(["update-ref", "refs/heads/main", main]).status().unwrap().success());
        mirrors
    }

    fn set(r: &Rig, key: &str, value: &Value) {
        let mut guard = r.store.lock().unwrap();
        let snap = guard.snapshot_mut();
        let mut project: crate::store::Project = serde_json::from_value(json!({ "name": "p", "description": "", "created_ms": 0 })).unwrap();
        project.extra.insert(crate::kind_identity::PROJECT_CONFIG_KEY.to_owned(), json!({ "ci": { key: value } }));
        snap.projects.insert("p".into(), project);
        snap.principals.insert("root".into(), serde_json::from_value(json!({ "name": "root", "domain_admin": true, "active": true, "keys": [], "created_ms": 0 })).unwrap());
    }

    // danger: lost-data: a job's own commit, or a job that is not fabd's own, fills the folder that every later job of the project builds on.
    #[test]
    fn fabd_alone_fills_a_shared_folder_with_what_the_origin_says_main_is() {
        let c = commits("shared-fill");
        let mut flagged = ran(&c, "flagged", 5, JobState::Succeeded, &["cargo", "test", "-p", "flagged"]);
        flagged.env.insert("RUSTFLAGS".into(), "-g".into());
        let r = rig("shared-fill", vec![ran(&c, "a", 30, JobState::Succeeded, &["cargo", "test", "-p", "app"]), ran(&c, "b", 20, JobState::Succeeded, &["cargo", "check", "-p", "app", "-p", "lib"]),
            ran(&c, "c", 10, JobState::Succeeded, &["cargo", "test", "-p", "app", "--", "one"]), ran(&c, "bad", 9, JobState::Failed, &["cargo", "test", "-p", "nosuch"]), flagged]);
        let mirrors = stores(&r, &c, &c.base);
        let look = |now: u64| r.engine.fill_shared_bases_of(now, || Ok(mirrors.clone()));
        let now = now_ms();
        for j in r.store.lock().unwrap().snapshot().jobs.values() { r.engine.hear_lane_head(j); }
        for (i, (value, of)) in [(json!({ "nodes": ["other"], "origin": ORIGIN }), "on for another node alone"), (json!({ "nodes": ["n"], "origin": "https://example.com/other.git" }), "no mirror of its origin")].iter().enumerate() {
            set(&r, "shared_base", value);
            assert_eq!(look(now + i as u64 * 20 * MIN), Vec::<String>::new(), "{of}");
        }
        set(&r, "shared_base", &json!({ "nodes": ["n"], "origin": ORIGIN }));
        let first = look(now + 40 * MIN);
        assert_eq!(first.len(), 1);
        let job = r.job(&first[0]).unwrap();
        assert_eq!((job.extra[FILL_KEY].as_str(), job.extra["tip"].as_str(), job.pin_host.as_deref(), job.env.len()), (Some("n"), Some(c.base.as_str()), Some("n"), 0), "main as its origin has it, not as a submitter says");
        assert_eq!(job.command[4..], ["test -p app", "check -p app -p lib"], "the words of the jobs that ended well");
        assert_eq!(look(now + 200 * MIN), Vec::<String>::new(), "one at a time");
        // It ended and a job came since: due after an hour if main moved, also when it failed.
        let at = |state: JobState, main: &str, min: u64| {
            { let mut guard = r.store.lock().unwrap();
              let snap = guard.snapshot_mut();
              let others: Vec<String> = snap.jobs.values().filter(|j| j.job_id != first[0] && j.extra.contains_key(FILL_KEY)).map(|j| j.job_id.clone()).collect();
              for id in others { snap.jobs.remove(&id); }
              snap.jobs.get_mut(&first[0]).unwrap().state = state;
              let mut next = ran(&c, "next", 0, JobState::Succeeded, &["cargo", "test", "-p", "app"]);
              next.created_ms = now + 2 * MIN;
              snap.jobs.insert("next".into(), next); }
            stores(&r, &c, main);
            *r.engine.fill_looks.lock().unwrap() = Looks::default();
            look(now + min * MIN).len()
        };
        assert_eq!(at(JobState::Succeeded, &c.base, 90), 0, "main stands where it stood");
        assert_eq!((at(JobState::Succeeded, &c.main, 50), at(JobState::Failed, &c.main, 90), at(JobState::Succeeded, &c.main, 90)), (0, 1, 1));
        // A request that says it is one is a job like any other.
        let mut req: SubmitRequest = serde_json::from_value(json!({ "project": "p", "repo": "r", "command": ["cargo", "test"], "shared_fill": "n", "extra": { "shared_fill": "n" }, "min_cores": 1, "max_cores": 1 })).unwrap();
        req.workdir = Some(std::env::temp_dir().to_string_lossy().into_owned());
        assert!(req.shared_fill.is_none());
        let asked = r.engine.submit_job("alice", req).unwrap()["job"].as_str().unwrap().to_owned();
        assert!(!r.job(&asked).unwrap().extra.contains_key(FILL_KEY));
        for bad in [json!(true), json!(["n"]), json!({ "nodes": ["n"] }), json!({ "nodes": true, "origin": "--upload-pack=x" }), json!({ "nodes": 1, "origin": ORIGIN })] {
            assert!(SharedBase::of(Some(&json!({ "ci": { "shared_base": bad } }))).is_err(), "{bad}");
        }
    }
}
