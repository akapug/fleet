//! Who fills a project's shared warm folder (`ci.shared_base`): fabd alone, by a job of its own. No other job's output ever stands in one.
//!
//! A filler builds main's newest head with the command here, never a caller's, and with no env of a caller. It runs as every job
//! does, in its own sandbox and its own layer over the folder that stands, and only when it ended clean does the node lay the
//! next folder beside the old one (node_runner _cb_next). At most one is under way for a project's repository on a node.
//! What main is, the project's origin says (`origin` of the setting, read in fab's own mirror of it), never a job's submitter.
//! What it builds is what the project's jobs of the last day built, on any node: cargo names a unit by the packages asked for together (their
//! features join), so a folder made with other words would hold units nobody reads.

use super::{JobEngine, JobRecord, JobState, StoreSnapshot, SubmitRequest, Value};
use crate::mirror::MirrorConfig;
use crate::project_config::{SharedBase, SharedPackages};
use crate::requirements::cargo_builds;
use crate::sources::SourceStore;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// Of a job that fills a shared folder: the node it is for. fabd's own word, never a request's.
pub(crate) const FILL_KEY: &str = "shared_fill";
/// A filler, of Cargo's folder or of packages: work nobody waits for. None runs while a game holds its node.
pub(super) fn is_filler(job: &JobRecord) -> bool { job.extra.contains_key(FILL_KEY) }
/// Why a filler that waited for a node ended (`end_held_fillers`).
const HELD_END: &str = "its node takes no work now; fabd asks for it again once the node does and a job there misses it";
/// Between two looks: each walks the jobs held in memory once.
const LOOK_EVERY_MS: u64 = 60_000;
/// A filler that failed is tried again after this: one that can lay none here ends before it builds (node_runner _cb_can), and one
/// main breaks ends at that build.
const EVERY_MS: u64 = 3_600_000;
/// A folder is made anew at most this often, and only when main moved and a job used the node since.
const SPACED_MS: u64 = 2 * EVERY_MS;
/// And so much later as it cost the node's drive: one hour for each so many bytes the last filler wrote there. In
/// memory it writes next to nothing; where its layer found no room there, a folder an hour was the most any job
/// wrote on that node.
const WRITTEN_AN_HOUR: u64 = 3_000_000_000;
/// Sooner than that, where main's versions moved: a lock file with so many new lines names each crate anew, and
/// every job over the folder compiles them all.
const SOON_MS: u64 = 10 * LOOK_EVERY_MS;
const LOCK_LINES: usize = 10;
/// And only when so many jobs ended well there since: a new folder costs fleet 1,400 to 5,000 CPU s and 2.5 GB, an
/// old one each job that reads it 100 to 200 CPU s, for the crates main changed. A project with a build now and
/// then keeps its warm slots.
const USES_MIN: usize = 10;
/// More where making it cost more: one for each so many CPU seconds of the last filler.
const CPU_S_A_USE: u64 = 150;
/// After a look that asked git and submitted nothing (main stands where it stood, or no filler was taken): no job is on record of it.
const ASK_AGAIN_MS: u64 = 10 * LOOK_EVERY_MS;
/// How far back on main a commit is looked for that the source store holds: a landing's tests bring each new head there.
const MAIN_BACK: usize = 64;
/// The words a filler builds are those of the jobs this far back, the most used first, and no more of them than this.
const WORDS_FROM_MS: u64 = 24 * 3_600_000;
const WORDS_MAX: usize = 40;
/// And only the words one in so many of those jobs says: of fleet's forty a dozen were in under 30 of a day's 6,000
/// jobs, and each filler of five nodes built them every hour.
const WORD_JOBS: usize = 200;
const GIT_WAIT: Duration = Duration::from_secs(5);

/// A filler's wall. It begins no word past the half: what stands then, the most used words, is a folder too, and the next filler goes on.
const FILL_WALL_S: u64 = 3600;
/// $1 is the project's own line (`fill` of the setting; none: empty), run first and ended after three quarters of
/// the wall: cargo knows each unit that was cut or failed as not built. Then each word is one build, as cargo's own
/// words are not the line's: one project's script sets a profile of its own, so 287 crates its other jobs read were
/// not in the folder. A word main cannot answer (a package or a feature it no longer has) is passed over before it
/// compiles, one that does not build after.
const FILL_SH: &str = r#"f=$1; shift; at=$(date +%s); ok=1; no=
[ -z "$f" ] || { echo "fabd: $f"; timeout 2700 sh -c "$f"; ok=$?; [ $ok != 124 ] || { echo "fabd: its time is over: what stands is laid, the next filler builds the rest"; ok=0; }; [ $ok = 0 ] || exit $ok; }
for d in . rust; do ! grep -qs '^\[workspace' "$d/Cargo.toml" || break; done; cd "$d" || exit
for b do
  [ $(($(date +%s) - at)) -lt 1800 ] || { echo "fabd: half of its time is over: the next filler builds the rest, from cargo $b on"; break; }
  a=${b#* }; t=; [ "$a" != "$b" ] || a=
  for w in $a; do case "$w" in --release|--tests|--all-targets|--profile=*) ;; *) t="$t $w";; esac; done
  cargo tree --locked --offline --depth 0 $t >/dev/null 2>&1 || { echo "fabd: not on main: cargo $b"; continue; }
  case "$b" in test*) set -- test --no-run;; build*) set -- build;; *) set -- check;; esac
  echo "fabd: cargo $* $a"; if cargo "$@" --locked --offline $a; then ok=0; else echo "fabd: main does not build cargo $b"; no="$no, $b"; fi
done
[ $ok != 0 ] || [ -z "$no" ] || echo "red on purpose: main does not build${no#,}"  # the folder is good all the same (crate::engine::log_says)
exit $ok"#;

/// Project, repository and node.
type Key = (String, String, String);

/// The second word of a packages filler's command; the node runs its own install and none of it (crate::pkg_base).
pub(crate) const PACKAGES_FILL: &str = "fabd-pkg-fill";
/// How far back a job's placement asks for packages, and how long one install input is not asked for again on a node.
const PACKAGES_FROM_MS: u64 = 10 * LOOK_EVERY_MS;
const PACKAGES_AGAIN_MS: u64 = EVERY_MS;
/// How many commits one look lists, of all projects; the rest are for the next, a minute later.
const LISTS_A_LOOK: usize = 20;

/// Where a project's packages may be asked for: the key, and the commits jobs ran there lately, the newest first.
struct Wanted { key: Key, tips: Vec<String> }

/// What the looks know for an hour (PACKAGES_AGAIN_MS): each commit's install input, listed once however many nodes ran it, and the
/// inputs a filler was asked for, by project, repository and node.
#[derive(Default)]
pub(super) struct Asked { inputs: HashMap<String, (u64, Option<String>)>, fills: HashMap<String, u64> }

impl Asked {
    fn commit(project: &str, repo: &str, tip: &str) -> String { format!("{project}/{repo} {tip}") }
    fn fill(input: &str, project: &str, repo: &str, host: &str) -> String { format!("{input}\n{project}\n{repo}\n{host}") }
}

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

/// Whether this command names an install: where that leaves no packages, it failed, and its end is the job's own.
pub(super) fn installs(command: &[String]) -> bool {
    command.join(" ").split([';', '&', '|', '\n']).any(|part| {
        let words: Vec<&str> = part.split_whitespace().map(|w| w.trim_matches(['"', '\'', '(', ')', '{', '}'])).collect();
        let at = words.iter().position(|w| matches!(w.rsplit('/').next(), Some("pnpm" | "npm" | "yarn" | "bun")));
        at.is_some_and(|at| words[at + 1..].iter().take_while(|w| !matches!(**w, "exec" | "run" | "dlx" | "x")).any(|w| matches!(*w, "install" | "i" | "ci" | "add")))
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

/// What the node is told of the prepared packages for a job of this project there (SharedPackages::word). A setting that does not read is off.
pub(super) fn packages_word(snap: &StoreSnapshot, job: &JobRecord, host: &str) -> Option<&'static str> {
    SharedPackages::of(crate::project_config::in_force(snap.projects.get(&job.project)).as_ref()).ok()?.word(host, job.extra.get("docker").and_then(Value::as_bool) == Some(true))
}

/// The addresses being fetched now (keep_main), and those said to be unreadable.
#[derive(Default)]
pub(super) struct Fetches { busy: std::collections::HashSet<String>, said: std::collections::HashSet<String> }

#[derive(Default)]
pub(super) struct Looks { at_ms: u64, not_before: HashMap<Key, u64>, packages_after: String }

#[derive(Default)]
struct Seen { used: Vec<u64>, uses_min: usize, fill_ms: u64, every_ms: u64, fill_tip: String, fill_live: bool, short: bool }

/// A folder that may be made anew, as the store's record says it: what the project's jobs ran, and the commit it was last filled with.
struct Due { key: Key, auto: bool, soon: bool, origin: String, fill: Option<String>, branch: String, fill_tip: String, commands: Vec<Vec<String>> }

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
        self.end_held_fillers(now);
        let (due, mut wanted, by) = {
            let Ok(guard) = self.lock_store() else { return Vec::new() };
            let snap = guard.snapshot();
            let Some(by) = snap.principals.values().find(|p| p.active && p.domain_admin).map(|p| p.name.clone()) else { return Vec::new() };
            let (mut due, mut wanted) = (Self::fills_due(snap, now, &held), Self::packages_wanted(snap, now));
            due.retain(|d| self.takes_filler(snap, &d.key.2, &by, now));
            wanted.retain(|w| self.takes_filler(snap, &w.key.2, &by, now));
            (due, wanted, by)
        };
        if due.is_empty() && wanted.is_empty() { return Vec::new(); }
        // From here on without the store's lock: git, and the reading of a day of commands.
        let mirrors = mirrors();
        // Packages are asked about at every look, never held back ASK_AGAIN_MS: each job on a new lock installs all of it until the
        // node has its base, and fill_packages asks once for one install input.
        // One at a time on a node, whichever project it is for.
        // Rotate first choice of the list budget and of each shared node by project, not by how many nodes
        // it used. Even commits without a lock cost a list: a busy first project could starve all the others.
        if let Ok(mut looks) = self.fill_looks.lock() {
            let start = wanted.partition_point(|w| w.key.0 <= looks.packages_after);
            wanted.rotate_left(start);
            if let Some(first) = wanted.first() { looks.packages_after.clone_from(&first.key.0); }
        }
        let (mut taken, mut lists): (Vec<String>, usize) = (Vec::new(), LISTS_A_LOOK);
        let mut filled: Vec<String> = wanted.into_iter().filter_map(|want| {
            if taken.contains(&want.key.2) { return None; }
            let host = want.key.2.clone();
            let what = format!("{}/{} on {}", want.key.0, want.key.1, want.key.2);
            match self.fill_packages(&by, &want, &mut lists, now) {
                Ok(job) => { if job.is_some() { taken.push(host); } job }
                Err(why) => { eprintln!("fabd: no filler of the packages of {what}: {why}"); None }
            }
        }).collect();
        filled.extend(due.into_iter().filter_map(|due| {
            let key = due.key.clone();
            let what = format!("{}/{} on {}", key.0, key.1, key.2);
            // A recorded address has no one else to keep its mirror: fabd does, and reads what the last fetch brought.
            if let (true, Ok(m)) = (due.auto, &mirrors) {
                self.keep_main(m, &due.origin, &due.branch);
                // Not fetched yet, or not to be had: keep_main says which, once.
                if crate::mirror::newest_of(m, &due.origin, &due.branch, 1).is_err() {
                    if let Ok(mut looks) = self.fill_looks.lock() { looks.not_before.insert(key, now + ASK_AGAIN_MS); }
                    return None;
                }
            }
            match mirrors.as_ref().map_err(Clone::clone).and_then(|m| self.submit_fill(&by, due, m)) {
                Ok(Some(id)) => return Some(id), // The job itself holds the next look back, unless it ended unbegun.
                Ok(None) => {}
                Err(why) => eprintln!("fabd: no filler of the shared folder of {what}: {why}"),
            }
            if let Ok(mut looks) = self.fill_looks.lock() { looks.not_before.insert(key, now + ASK_AGAIN_MS); }
            None
        }));
        filled
    }

    /// fabd's own mirror of a recorded address, made or refreshed on a thread of its own (git over a network may take
    /// minutes, and this is the watchdog's), one at a time an address. One that cannot be read is said once; no filler runs
    /// without the mirror, so the project's jobs keep their warm slots.
    fn keep_main(&self, mirrors: &MirrorConfig, origin: &str, branch: &str) {
        let Ok(mut fetches) = self.main_fetches.lock() else { return };
        if !fetches.busy.insert(origin.to_owned()) { return; }
        let (held, mirrors, origin, branch) = (std::sync::Arc::clone(&self.main_fetches), mirrors.clone(), origin.to_owned(), branch.to_owned());
        std::thread::spawn(move || {
            let got = crate::mirror::keep(&mirrors, &origin).and_then(|()| crate::mirror::newest_of(&mirrors, &origin, &branch, 1));
            let Ok(mut fetches) = held.lock() else { return };
            fetches.busy.remove(&origin);
            if let Err(why) = got {
                if fetches.said.insert(origin.clone()) { eprintln!("fabd: ci.shared_base stays off where main is {origin}: fabd cannot read it ({why})"); }
            }
        });
    }

    /// Whether `host` takes work now, as placement reads it: under no hold, drain or game, not booked whole, and it answers.
    fn takes_filler(&self, snap: &StoreSnapshot, host: &str, by: &str, now: u64) -> bool {
        snap.nodes.get(host).is_some_and(|n| self.takes_soon(snap, n, (by, None), None, false, 1, now))
    }

    /// A filler is pinned: where its node stopped taking work before it began, or a game sent it back, it would stand
    /// in line until that ends. It ends instead, and what it was for counts as not asked.
    fn end_held_fillers(&self, now: u64) {
        let held = |snap: &StoreSnapshot, job: &JobRecord| job.state == JobState::Accepted && job.assigned_host.is_none()
            && job.extra.get(FILL_KEY).and_then(Value::as_str).is_some_and(|host| !self.takes_filler(snap, host, &job.submitted_by, now));
        let waiting: Vec<(String, String)> = match self.lock_store() {
            Ok(guard) => { let snap = guard.snapshot(); snap.jobs.values().filter(|j| held(snap, j)).filter_map(|j| Some((j.job_id.clone(), j.extra.get(FILL_KEY)?.as_str()?.to_owned()))).collect() }
            Err(_) => return,
        };
        for (id, host) in waiting {
            // A terminal job is returned unchanged without calling the judge. Do not undo a hand stop or a completed fill.
            let job = match self.cancel_job_judged(&id, |s, j| held(s, j).then(|| (Some(HELD_END.to_owned()), None))) {
                Ok(Some(j)) if j.state == JobState::Cancelled && j.extra.get("reason").and_then(Value::as_str) == Some(HELD_END) => j,
                Ok(_) => continue,
                Err(e) => { eprintln!("fabd: the filler {id} waits for {host} and was not ended: {}", e.message); continue; }
            };
            if job.command.get(1).map(String::as_str) != Some(PACKAGES_FILL) { continue; }
            let Some(tip) = job.extra.get("tip").and_then(Value::as_str) else { continue };
            // The hour of this commit's install input on this node alone: what the commit lists stays true.
            if let Ok(mut asked) = self.packages_asked.lock() {
                let input = asked.inputs.get(&Asked::commit(&job.project, &job.repo, tip)).and_then(|(_, i)| i.clone());
                if let Some(input) = input { asked.fills.remove(&Asked::fill(&input, &job.project, &job.repo, &host)); }
            }
        }
    }

    /// Where a job that may read prepared packages was placed lately: that node may hold no base for the lock file of its commit. One
    /// that holds it answers its filler at once (crate::pkg_base). None while one is under way there.
    fn packages_wanted(snap: &StoreSnapshot, now: u64) -> Vec<Wanted> {
        let mut wanted: BTreeMap<Key, Vec<(u64, &str)>> = BTreeMap::new();
        let mut filling: Vec<&str> = Vec::new();
        for job in snap.jobs.values() {
            if job.command.get(1).map(String::as_str) == Some(PACKAGES_FILL) {
                if let Some(host) = job.extra.get(FILL_KEY).and_then(Value::as_str).filter(|_| job.state.is_live()) { filling.push(host); }
                continue;
            }
            let (Some(host), Some(tip)) = (job.assigned_host.as_deref(), job.extra.get("tip").and_then(Value::as_str)) else { continue };
            if now.saturating_sub(job.created_ms) > PACKAGES_FROM_MS || job.workdir.is_some() || crate::requirements::effective_unsandboxed(&job.extra)
                || !fleetd_infra::crypto::is_full_sha(tip) || removes_packages(&job.command) || packages_word(snap, job, host) != Some("use") { continue; }
            wanted.entry((job.project.clone(), job.repo.clone(), host.to_owned())).or_default().push((job.created_ms, tip));
        }
        wanted.into_iter().filter(|(key, _)| !filling.contains(&key.2.as_str())).map(|(key, mut ran)| {
            ran.sort_unstable_by(|a, b| b.cmp(a));
            let mut tips: Vec<String> = Vec::new();
            for (_, tip) in ran { if !tips.iter().any(|t| t == tip) { tips.push(tip.to_owned()); } }
            Wanted { key, tips }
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

    /// The filler of one wish: for the newest job's install input that was not asked for on that node within PACKAGES_AGAIN_MS. A
    /// commit without a pnpm lock file has none.
    ///
    /// A job's commit may be anybody's branch, and its base reaches no job but those that would run the same: the fill sees the
    /// files an install reads and nothing else of the commit, the node names the base by the hash of all of them (crate::pkg_base),
    /// and the folder is the repository's own. So what a branch's install hooks or registry put in a base, only a job reads whose
    /// own install would run those hooks against that registry.
    fn fill_packages(&self, by: &str, want: &Wanted, lists: &mut usize, now: u64) -> Result<Option<String>, String> {
        let (project, repo, host) = &want.key;
        let bare = SourceStore::bare_repo_path(&self.config.data_dir.join("repos"), project, repo).map_err(|e| e.message)?;
        let git = |args: &[&str]| -> Result<String, String> {
            let mut git = crate::requirements::source_git(&bare);
            git.args(args);
            let read = fleetd_infra::child::bounded(&mut git, None, GIT_WAIT).map_err(|e| e.to_string())?;
            if !read.ok() { return Err(format!("git {}: {}", args.join(" "), String::from_utf8_lossy(&read.err).trim())); }
            Ok(String::from_utf8_lossy(&read.out).into_owned())
        };
        let mut found = None;
        {
            // The looks alone take this lock, one at a time.
            let mut asked = self.packages_asked.lock().map_err(|e| e.to_string())?;
            asked.inputs.retain(|_, (at, _)| now.saturating_sub(*at) < PACKAGES_AGAIN_MS);
            asked.fills.retain(|_, at| now.saturating_sub(*at) < PACKAGES_AGAIN_MS);
            for tip in &want.tips {
                let commit = Asked::commit(project, repo, tip);
                if !asked.inputs.contains_key(&commit) {
                    if *lists == 0 { break; }
                    *lists -= 1;
                    // A commit the store cannot list is passed over, as one without a lock file: it must not keep the others' away.
                    let listed = git(&["-c", "core.quotePath=false", "ls-tree", "-r", tip]).unwrap_or_else(|why| { eprintln!("fabd: no packages asked for {commit}: {why}"); String::new() });
                    asked.inputs.insert(commit.clone(), (now, install_input(&listed).map(|i| fleetd_infra::crypto::sha256_hex(i.as_bytes()))));
                }
                let Asked { inputs, fills } = &mut *asked;
                let Some((at, Some(input))) = inputs.get_mut(&commit) else { continue };
                if let std::collections::hash_map::Entry::Vacant(new) = fills.entry(Asked::fill(input, project, repo, host)) {
                    // A second node can ask late in the first node's hour. Keep the lookup end_held_fillers
                    // needs until this fill expires too, without extending any other node's cooldown.
                    *at = now;
                    new.insert(now);
                    found = Some(tip);
                    break;
                }
            }
        }
        let Some(tip) = found else { return Ok(None) };
        let tree = git(&["rev-parse", "--verify", &format!("{tip}^{{tree}}")])?.trim().to_owned();
        let mut req: SubmitRequest = serde_json::from_value(json!({
            "project": project, "repo": repo, "tip": tip, "command": ["true", PACKAGES_FILL], "kind": "BUILD",
            "min_cores": 1, "max_cores": 4, "pin_host": host, "strict": true, "strict_reason": "prepares the project's packages there", "priority": crate::RESEARCH_PRIORITY,
        })).map_err(|e| e.to_string())?;
        (req.source_bare_dir, req.verified_tree, req.shared_fill) = (Some(bare.clone()), Some(tree), Some(host.clone()));
        let answer = self.submit_job(by, req).map_err(|e| e.message)?;
        answer["job"].as_str().map(|id| Some(id.to_owned())).ok_or_else(|| "the submit named no job".to_owned())
    }

    /// The lines main's lock files gained between two commits; 0 where that does not read.
    fn lock_lines(bare: &std::path::Path, from: &str, to: &str) -> usize {
        let mut git = crate::requirements::source_git(bare);
        git.args(["diff", "--numstat", "--no-ext-diff", from, to, "--", "*Cargo.lock"]);
        let read = fleetd_infra::child::bounded(&mut git, None, GIT_WAIT).ok().filter(fleetd_infra::child::Bounded::ok);
        read.map_or(0, |r| r.out_text().lines().filter_map(|l| l.split('\t').next()?.parse::<usize>().ok()).sum())
    }

    /// The filler's job, or None: main stands where the last one read it, or no job said in words what it builds.
    fn submit_fill(&self, by: &str, due: Due, mirrors: &MirrorConfig) -> Result<Option<String>, String> {
        let (project, repo, host) = &due.key;
        let bare = SourceStore::bare_repo_path(&self.config.data_dir.join("repos"), project, repo).map_err(|e| e.message)?;
        let (tip, tree) = Self::main_of(&bare, mirrors, &due.origin, &due.branch)?;
        if tip == due.fill_tip || due.soon && Self::lock_lines(&bare, &due.fill_tip, &tip) < LOCK_LINES { return Ok(None); }
        let said: Vec<Vec<String>> = due.commands.iter().map(|c| cargo_builds(c)).collect();
        // Where hardly a job says them (all build through a script), the folder would lack what they read and cost them
        // their warm slots. Fleet, whose landings go through scripts too, says them in 36 to 74 of 100 jobs and gains.
        let told = said.iter().filter(|w| !w.is_empty()).count();
        if due.fill.is_none() && told * 4 < said.len().max(1) { return Err(format!("only {told} of its {} jobs of the last day say in words what cargo builds: give ci.shared_base a \"fill\" line", said.len())); }
        let mut words: HashMap<String, u32> = HashMap::new();
        for w in said.into_iter().flatten() { *words.entry(w).or_default() += 1; }
        let mut words: Vec<_> = words.into_iter().collect();
        words.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let command: Vec<String> = ["sh", "-c", FILL_SH, "fabd-fill", due.fill.as_deref().unwrap_or_default()].into_iter().map(str::to_owned).chain(words.into_iter().filter(|(_, n)| *n as usize * WORD_JOBS >= told).take(WORDS_MAX).map(|(w, _)| w)).collect();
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
        let mut on: HashMap<(&str, &str), Option<SharedBase>> = HashMap::new();
        // A job that ended well says a folder is used, and with which words. One that failed may never have built.
        let uses = |job: &JobRecord| job.state == JobState::Succeeded && now.saturating_sub(job.created_ms) <= WORDS_FROM_MS && Self::reads_shared(job);
        let mut seen: HashMap<(&str, &str, &str), Seen> = HashMap::new();
        // Of all nodes: one that runs mostly the project's scripts, or came yesterday, builds for the same jobs as the others.
        let mut commands: HashMap<(&str, &str), Vec<&[String]>> = HashMap::new();
        for job in snap.jobs.values() {
            let Some(base) = on.entry((&job.project, &job.repo)).or_insert_with(|| Self::shared_base(snap, &job.project, &job.repo)) else { continue };
            let fill = job.extra.get(FILL_KEY).and_then(Value::as_str);
            // Both fillers carry the node, but a package install never builds a Cargo folder.
            if fill.is_some() && job.command.get(1).map(String::as_str) == Some(PACKAGES_FILL) { continue; }
            // One that ended unbegun (end_held_fillers) laid nothing: the next does not wait for its hour.
            if fill.is_some() && job.state == JobState::Cancelled && job.extra.get("reason").and_then(Value::as_str) == Some(HELD_END) { continue; }
            let used = fill.is_none() && uses(job);
            if used { commands.entry((&job.project, &job.repo)).or_default().push(&job.command); }
            let Some(host) = fill.or(job.assigned_host.as_deref()).filter(|h| base.on(h) && (!base.auto || Self::lays_layers(snap, h))) else { continue };
            let at = seen.entry((&job.project, &job.repo, host)).or_default();
            if fill.is_some() {
                // By itself on, one that did not end well (its layer found no memory) is not asked again for an hour.
                at.short |= base.auto && !job.state.is_live() && job.state != JobState::Succeeded && now.saturating_sub(job.created_ms) < EVERY_MS;
                at.fill_live |= job.state.is_live();
                if job.created_ms >= at.fill_ms {
                    at.fill_ms = job.created_ms;
                    let cpu = job.extra.get("terminal_resources").and_then(|r| r.get("cpu_usec")?.as_u64()).unwrap_or(0) / 1_000_000;
                    at.uses_min = (cpu / CPU_S_A_USE) as usize;
                    let drives = job.extra.get("terminal_resources").and_then(|r| r.get("drives")).and_then(Value::as_array);
                    // What the drives say at the command's end, and what _lay_fold wrote when the node laid this filler's layer into
                    // the project's next shared folder (foldwrote-v1, the node's $ATT.foldwrote): the fold's bytes stand in no drive
                    // reading, taken inside the scope before _cb_next ran. A filler whose layer was on the drive counts both.
                    let fold = job.extra.get("terminal_resources").and_then(|r| r.get("fold_wrote_bytes")).and_then(Value::as_u64).unwrap_or(0);
                    let wrote = drives.into_iter().flatten().filter_map(|d| d.get("written_bytes")?.as_u64()).max().unwrap_or(0) + fold;
                    at.every_ms = (if job.state == JobState::Failed { EVERY_MS } else { SPACED_MS }).max((wrote / (WRITTEN_AN_HOUR / 1000)).saturating_mul(EVERY_MS / 1000));
                    // One the node refused before it built (node_runner _fab_refuse) read nothing of main: main need not move for the
                    // next. A project that lands rarely got none after its cure.
                    let refused = job.state == JobState::Failed && job.exit_code == Some(125);
                    at.fill_tip = job.extra.get("tip").and_then(Value::as_str).filter(|_| !refused).unwrap_or_default().to_owned();
                }
            } else if used { at.used.push(job.created_ms); }
        }
        let mut due: Vec<Due> = seen.into_iter().filter_map(|((project, repo, host), at)| {
            let key = (project.to_owned(), repo.to_owned(), host.to_owned());
            if at.fill_live || at.short || at.used.iter().filter(|ms| **ms > at.fill_ms).count() < at.uses_min.max(USES_MIN) || now.saturating_sub(at.fill_ms) < SOON_MS || held.contains(&key) { return None; }
            let base = on.get(&(project, repo))?.as_ref()?;
            let branch = base.branch.clone().unwrap_or_else(|| Self::main_branch(snap, project, repo));
            Some(Due { key, auto: base.auto, soon: now.saturating_sub(at.fill_ms) < at.every_ms, origin: base.origin.clone(), fill: base.fill.clone(), branch, fill_tip: at.fill_tip, commands: commands.get(&(project, repo)).into_iter().flatten().map(|c| c.to_vec()).collect() })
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
        let branch = |lock: &str, file: &str| {
            let blob = git(&["hash-object", "-w", "--stdin"], lock);
            let tree = git(&["mktree"], &format!("100644 blob {blob}\tpnpm-lock.yaml\n100644 blob {blob}\t{file}\n"));
            git(&["commit-tree", &tree, "-m", file], "")
        };
        let (one, same, patch, two, npm, docker) = (branch("one\n", "a.ts"), branch("one\n", "b.ts"), branch("one\n", "café.patch"), branch("two\n", "a.ts"), branch("three\n", "a.ts"), branch("four\n", "a.ts"));
        let now = now_ms();
        let job = |id: &str, tip: &str, min: u64, command: &str| {
            let mut j = ran(&c, id, 0, JobState::Running, &["sh", "-c", command]);
            j.created_ms = now - min * MIN;
            j.extra.insert("tip".into(), json!(tip));
            j
        };
        let mut boxed = job("docker", &docker, 0, "pnpm test");
        boxed.extra.insert("docker".into(), json!(true));
        let r = rig("pkg-fill", vec![job("no", &c.one, 4, "pnpm test"), job("gone", &"0".repeat(40), 3, "pnpm test"), job("npm", &npm, 3, "npm ci"), job("patch", &patch, 3, "pnpm test"), job("two", &two, 2, "pnpm test"), job("same", &same, 1, "pnpm test"), job("one", &one, 0, "pnpm test"), boxed]);
        stores(&r, &c, &c.base);
        // Without a setting, and with no mirror read: the newest job's first, one at a time on a node, once for two commits of one input.
        let look = |min: u64| { *r.engine.fill_looks.lock().unwrap() = Looks::default(); r.engine.fill_shared_bases_of(now + min * MIN, || Err("no mirrors".into())) };
        let looks = |from: u64| {
            let mut tips = Vec::new();
            for min in from..from + 5 {
                for id in look(min) {
                    // The rig's executor ends it on a thread of its own.
                    let mut job = r.job(&id).unwrap();
                    while !job.state.is_terminal() { job = r.engine.wait_job(&id, Some(job.revision), 60_000).unwrap(); }
                    assert_eq!((job.command[1].as_str(), job.extra[FILL_KEY].as_str(), job.pin_host.as_deref(), job.env.len()), (PACKAGES_FILL, Some("n"), Some("n"), 0));
                    tips.push(job.extra["tip"].as_str().unwrap().to_owned());
                }
            }
            tips
        };
        for off in [json!(false), json!({ "nodes": ["other"] })] { set(&r, "shared_packages", &off); assert_eq!(looks(0), Vec::<String>::new(), "{off}"); }
        set(&r, "shared_packages", &Value::Null);
        // One is under way there, of another project: none beside it.
        let mut other = ran(&c, "other", 0, JobState::Running, &["true", PACKAGES_FILL]);
        other.project = "q".into();
        other.extra.insert(FILL_KEY.into(), json!("n"));
        r.store.lock().unwrap().snapshot_mut().jobs.insert("other".into(), other);
        assert_eq!(look(0), Vec::<String>::new(), "one at a time on a node");
        r.store.lock().unwrap().snapshot_mut().jobs.remove("other");
        assert_eq!(looks(0), [one.clone(), two.clone(), patch], "every project's, the newest job's first, and none for a job with docker");
        set(&r, "shared_packages", &json!({ "nodes": true, "origin": ORIGIN }));
        assert_eq!(looks(5), [docker], "a project that names itself: its jobs with docker too; and none asked twice within the hour");
        for (j, min) in [("one", 57), ("two", 58)] { r.store.lock().unwrap().snapshot_mut().jobs.get_mut(j).unwrap().created_ms = now + min * MIN; }
        assert_eq!((look(58).len(), looks(65)), (0, vec![two, one]), "asked again after an hour: it may have failed, or gone from the node");
        for bad in [json!(true), json!(["n"]), json!({}), json!({ "nodes": 1 }), json!({ "nodes": true, "fill": "x" })] {
            assert!(SharedPackages::of(Some(&json!({ "ci": { "shared_packages": bad } }))).is_err(), "{bad}");
        }
    }

    fn hold(r: &Rig, kind: Option<&str>) {
        let mut guard = r.store.lock().unwrap();
        let holds = &mut guard.snapshot_mut().node_holds;
        holds.clear();
        if let Some(kind) = kind { holds.insert("n".into(), serde_json::from_value(json!({ "host": "n", "holder": "x", "reason": "held", "kind": kind, "created_ms": 0, "expires_ms": null })).unwrap()); }
    }

    /// The filler as it stands in line for its node: not begun, or sent back by a game.
    fn queue_again(r: &Rig, id: &str) {
        let mut seen = r.job(id).unwrap();
        while !seen.state.is_terminal() { seen = r.engine.wait_job(id, Some(seen.revision), 60_000).unwrap(); }
        let mut guard = r.store.lock().unwrap();
        let job = guard.snapshot_mut().jobs.get_mut(id).unwrap();
        (job.state, job.assigned_host, job.current_attempt_id, job.finished_ms) = (JobState::Accepted, None, None, None);
    }

    // danger: reached-people: a job of fabd's own that nobody asked for stands in line for hours, and a project's owner reads it as fab being full.
    #[test]
    fn no_filler_is_asked_for_or_left_in_line_where_the_node_takes_no_work() {
        let c = commits("held-fill");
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
        let now = now_ms();
        for (setting, command) in [("shared_packages", "pnpm test"), ("shared_base", "cargo test -p app")] {
            let words: Vec<&str> = command.split(' ').collect();
            // Packages are asked for unasked: the other filler's commit has no lock file.
            let tip = if setting == "shared_packages" { &locked } else { &c.two };
            let r = rig("held-fill", (0..USES_MIN).map(|i| { let mut j = ran(&c, &format!("j{i}"), 0, JobState::Succeeded, &words); j.extra.insert("tip".into(), json!(tip)); j }).collect());
            let mirrors = stores(&r, &c, tip);
            set(&r, setting, &json!({ "nodes": ["n"], "origin": ORIGIN }));
            // Keep the real look clock, including the cooldown for a look that submitted nothing.
            let look = |min: u64| r.engine.fill_shared_bases_of(now + min * MIN, || Ok(mirrors.clone()));
            let other = Asked::fill("i", "q", "repo", "n");
            r.engine.packages_asked.lock().unwrap().fills.insert(other.clone(), now);
            for (min, kind) in [(0, "game"), (4, "maintenance")] {
                hold(&r, Some(kind));
                assert!(look(min).is_empty(), "{setting}: none is asked for under a {kind} hold");
                hold(&r, None);
                let filler = look(min + 1);
                assert_eq!(filler.len(), 1, "{setting}: the hold ended, and the next miss asks at once");
                queue_again(&r, &filler[0]);
                assert!(look(min + 2).is_empty());
                assert_eq!(r.job(&filler[0]).unwrap().state, JobState::Accepted, "{setting}: one that waits for cores stays in line");
                hold(&r, Some(kind));
                assert!(look(min + 3).is_empty());
                assert_eq!(r.job(&filler[0]).unwrap().state, JobState::Cancelled, "{setting}: a {kind} hold ends the one in line");
                assert!(r.engine.packages_asked.lock().unwrap().fills.contains_key(&other), "{setting}: another project's hour stands");
            }
            hold(&r, None);
            assert_eq!(look(8).len(), 1, "{setting}: the second hold ended too");
        }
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

    // danger: lost-data: a folder others read is filled from an address a job named, or a small drive takes a fill nobody asked for.
    #[test]
    fn a_recorded_main_turns_the_shared_folder_on_and_fabd_alone_reads_it() {
        let c = commits("shared-auto");
        let origin = c.bare.to_str().unwrap().to_owned();
        let git = |args: &[&str], input: &str| {
            let mut run = crate::requirements::source_git(&c.bare);
            run.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args);
            String::from_utf8(fleetd_infra::child::bounded(&mut run, Some(input.as_bytes()), GIT_WAIT).unwrap().out).unwrap().trim().to_owned()
        };
        git(&["update-ref", "refs/heads/main", &c.base], "");
        let r = rig("shared-auto", (0..USES_MIN).map(|i| ran(&c, &format!("u{i}"), 8, JobState::Succeeded, &["cargo", "test"])).collect());
        set(&r, "shared_base", &Value::Null);
        let mut job = ran(&c, "a", 1, JobState::Accepted, &["cargo", "test"]);
        job.env.insert(crate::engine::SHARED_BASE_ENV.into(), "0 0".into());
        job.extra.insert("origin".into(), json!(origin));
        let sent = || r.engine.execution_request(r.store.lock().unwrap().snapshot(), &job, "att".into(), "n".into(), 2, None, Default::default()).env.get(crate::engine::SHARED_BASE_ENV).cloned();
        assert_eq!(sent(), None, "no recorded address: a job's own word changes nothing");
        r.store.lock().unwrap().snapshot_mut().repos.insert("p/repo".into(), serde_json::from_value(json!({ "project": "p", "name": "repo", "default_branch": "main", "created_ms": 0, "origin": origin })).unwrap());
        assert_eq!(sent(), None, "the computer fabd runs on lays no layer: nothing by itself there");
        assert!(JobEngine::fills_due(r.store.lock().unwrap().snapshot(), now_ms(), &[]).is_empty(), "and no filler there");
        r.store.lock().unwrap().snapshot_mut().nodes.get_mut("n").unwrap().executor = Some("nodes".into());
        assert_eq!(sent().as_deref(), Some("0 16 ram"), "recorded and unset: on, in memory alone");
        set(&r, "shared_base", &json!(false));
        assert_eq!(sent(), None, "false");
        set(&r, "shared_base", &json!({ "nodes": true, "origin": ORIGIN }));
        assert_eq!(sent().as_deref(), Some("0 16"), "a written setting is sent as before");
        r.store.lock().unwrap().snapshot_mut().repos.clear();
        set(&r, "shared_base", &json!({ "origin": origin, "branch": "dev" }));
        assert_eq!(sent().as_deref(), Some("0 16 ram"), "a project says it itself, with no admin's record: in memory alone");
        assert_eq!(JobEngine::fills_due(r.store.lock().unwrap().snapshot(), now_ms(), &[]).iter().map(|d| (d.auto, d.branch.as_str())).collect::<Vec<_>>(), [(true, "dev")]);
        r.store.lock().unwrap().snapshot_mut().repos.insert("p/repo".into(), serde_json::from_value(json!({ "project": "p", "name": "repo", "default_branch": "main", "created_ms": 0, "origin": origin })).unwrap());
        set(&r, "shared_base", &Value::Null);
        // fabd makes its mirror by itself: the first looks find none yet.
        let mirrors = stores(&r, &c, &c.base);
        let look = |now: u64| { *r.engine.fill_looks.lock().unwrap() = Looks::default(); r.engine.fill_shared_bases_of(now, || Ok(mirrors.clone())) };
        let now = now_ms();
        let first = crate::testwait::until("a filler once fabd's mirror stands", || look(now).into_iter().next());
        // It found no memory and failed: not asked again for an hour, though main's lock file moved.
        let lock = git(&["hash-object", "-w", "--stdin"], &"x\n".repeat(LOCK_LINES));
        let tree = git(&["mktree"], &format!("100644 blob {lock}\tCargo.lock\n"));
        let moved = git(&["commit-tree", &tree, "-p", &c.base, "-m", "lock"], "");
        git(&["update-ref", "refs/heads/main", &moved], "");
        let held = SourceStore::bare_repo_path(&r.engine.config.data_dir.join("repos"), "p", "repo").unwrap();
        assert!(crate::requirements::source_git(&held).args(["fetch", "-q", &origin, "main"]).status().unwrap().success());
        {
            let mut guard = r.store.lock().unwrap();
            let snap = guard.snapshot_mut();
            snap.jobs.get_mut(&first).unwrap().state = JobState::Failed;
            for i in 0..USES_MIN { let mut j = ran(&c, &format!("v{i}"), 0, JobState::Succeeded, &["cargo", "test"]); j.created_ms = now + MIN; snap.jobs.insert(j.job_id.clone(), j); }
        }
        crate::mirror::keep(&mirrors, &origin).unwrap();
        assert_eq!(look(now + 30 * MIN), Vec::<String>::new(), "short of memory half an hour ago");
        assert_eq!(look(now + 70 * MIN).len(), 1, "asked again after the hour");
        // The node's own function: by itself on, a layer the drive would take is none.
        let sh = crate::node_runner::REMOTE_RUN_SH;
        let rest = &sh[sh.find("_cb_lay() {").unwrap()..];
        let lay = |word: &str, lam: u8| std::process::Command::new("bash").args(["-uc", &format!("_lay_make() {{ LAM={lam}; }}; _cb_ram() {{ :; }}; FAB_TARGET_MOUNT=t; _CBA={word}\n{}_cb_lay", &rest[..rest.find("\n}\n").unwrap() + 3])]).status().unwrap().success();
        assert_eq!([lay("ram", 1), lay("ram", 0), lay("''", 0)], [true, false, true]);
        for bad in ["https://u:t@h/r.git", "https://ghp_token@h/r", "ssh://git:pw@h/r", "git:pw@h:r", "u@h:r@x/y", "ext::sh -c id", "-x", "https://h/r?token=1", "r"] {
            assert!(crate::project_config::repo_origin(bad).is_err(), "{bad}");
        }
        for good in ["https://github.com/o/r.git", "git@h:o/r.git", "ssh://git@h:22/r", "/srv/r.git"] { crate::project_config::repo_origin(good).unwrap(); }
    }

    // danger: lost-data: an hourly fill of 4 to 10 GB onto the drive, the folders it leaves behind never counted.
    #[test]
    fn a_filler_that_laid_9_gb_is_not_asked_again_for_three_hours() {
        let c = commits("fold-spaced");
        let gb = 1_000_000_000u64;
        let r = rig("fold-spaced", (0..USES_MIN).map(|i| ran(&c, &format!("u{i}"), 8, JobState::Succeeded, &["cargo", "test"])).collect());
        let mirrors = stores(&r, &c, &c.base);
        set(&r, "shared_base", &json!({ "nodes": ["n"], "origin": ORIGIN }));
        let now = now_ms();
        let look = |min: u64| r.engine.fill_shared_bases_of(now + min * MIN, || Ok(mirrors.clone()));
        // The first filler: main stands where it stood, and ten jobs have used the node since.
        let first = look(0);
        assert_eq!(first.len(), 1, "the first filler is asked for");
        // Main moves to a commit it has not filled with (its tip differs), and the trees are empty (no lock lines),
        // so the soon gate holds the next filler only while it stands within the last one's every_ms. One filler in
        // the record at a time, as it ended, with what its drives and its fold say; ten jobs came since.
        let at = |keep: &str, main: &str, min: u64, res: Value| -> Vec<String> {
            { let mut guard = r.store.lock().unwrap();
              let snap = guard.snapshot_mut();
              let others: Vec<String> = snap.jobs.values().filter(|j| j.job_id != keep && j.extra.contains_key(FILL_KEY)).map(|j| j.job_id.clone()).collect();
              for id in others { snap.jobs.remove(&id); }
              let job = snap.jobs.get_mut(keep).unwrap();
              job.state = JobState::Succeeded;
              // Its own created time, so the look's minute is exactly how long since it ended: the real clock ran a
              // few moments between capturing `now` and this filler's submit, which would stand a minute short of
              // every_ms and hold the next filler by the soon gate.
              job.created_ms = now;
              job.extra.insert("terminal_resources".into(), res);
              for i in 0..USES_MIN {
                  let mut next = ran(&c, &format!("next-{keep}-{i}"), 0, JobState::Succeeded, &["cargo", "test"]);
                  next.created_ms = now + MIN;
                  snap.jobs.insert(next.job_id.clone(), next);
              } }
            stores(&r, &c, main);
            *r.engine.fill_looks.lock().unwrap() = Looks::default();
            look(min)
        };
        // The record sees next to nothing: no drives reading and no fold. Two hours is its own wait.
        assert_eq!((at(&first[0], &c.main, 119, json!({})).len(), at(&first[0], &c.main, 120, json!({})).len()), (0, 1), "two hours at least");
        // 9 GB laid, 0 in its drives: not asked again after two hours, and after three.
        assert_eq!(at(&first[0], &c.main, 120, json!({ "fold_wrote_bytes": 9 * gb })).len(), 0, "9 GB laid: not after two hours");
        let second = at(&first[0], &c.main, 180, json!({ "fold_wrote_bytes": 9 * gb }));
        assert_eq!(second.len(), 1, "asked after three hours");
        // A filler whose layer was on the drive counts both: 6 in its drives and 6 laid, four hours.
        let both = json!({ "fold_wrote_bytes": 6 * gb, "drives": [{ "written_bytes": 6 * gb }] });
        assert_eq!(at(&second[0], &c.two, 120, both.clone()).len(), 0, "12 GB counted: not after two hours");
        assert_eq!(at(&second[0], &c.two, 240, both).len(), 1, "asked after four hours");
    }

    // danger: lost-data: a job's own commit, or a job that is not fabd's own, fills the folder that every later job of the project builds on.
    #[test]
    fn fabd_alone_fills_a_shared_folder_with_what_the_origin_says_main_is() {
        let c = commits("shared-fill");
        let mut flagged = ran(&c, "flagged", 5, JobState::Succeeded, &["cargo", "test", "-p", "flagged"]);
        flagged.env.insert("RUSTFLAGS".into(), "-g".into());
        let r = rig("shared-fill", vec![ran(&c, "a", 30, JobState::Succeeded, &["cargo", "test", "-p", "app"]), ran(&c, "b", 20, JobState::Succeeded, &["cargo", "check", "-p", "app", "-p", "lib"]),
            ran(&c, "c", 10, JobState::Succeeded, &["cargo", "test", "-p", "app", "--", "one"]), ran(&c, "bad", 9, JobState::Failed, &["cargo", "test", "-p", "nosuch"]), flagged, { let mut j = ran(&c, "far", 9, JobState::Succeeded, &["cargo", "build", "-p", "far"]); j.assigned_host = Some("m".into()); j }]);
        for i in 0..USES_MIN {
            let j = ran(&c, &format!("more{i}"), 8, JobState::Succeeded, &["cargo", "test", "-p", "app"]);
            r.store.lock().unwrap().snapshot_mut().jobs.insert(j.job_id.clone(), j);
        }
        let mirrors = stores(&r, &c, &c.base);
        let look = |now: u64| r.engine.fill_shared_bases_of(now, || Ok(mirrors.clone()));
        let now = now_ms();
        for j in r.store.lock().unwrap().snapshot().jobs.values() { r.engine.hear_lane_head(j); }
        for (i, (value, of)) in [(json!({ "nodes": ["other"], "origin": ORIGIN }), "on for another node alone"), (json!({ "nodes": ["n"], "origin": "https://example.com/other.git" }), "no mirror of its origin")].iter().enumerate() {
            set(&r, "shared_base", value);
            assert_eq!(look(now + i as u64 * 20 * MIN), Vec::<String>::new(), "{of}");
        }
        set(&r, "shared_base", &json!({ "nodes": ["n"], "origin": ORIGIN }));
        let game = |on: bool| {
            let mut guard = r.store.lock().unwrap();
            let holds = &mut guard.snapshot_mut().node_holds;
            if on { holds.insert("n".into(), serde_json::from_value(json!({ "host": "n", "holder": "x", "reason": "a game runs", "kind": "game", "created_ms": now, "expires_ms": null })).unwrap()); } else { holds.clear(); }
        };
        game(true);
        assert_eq!(look(now + 40 * MIN), Vec::<String>::new(), "none beside a game");
        game(false);
        let first = look(now + 42 * MIN);
        assert_eq!(first.len(), 1);
        let job = r.job(&first[0]).unwrap();
        assert_eq!((job.extra[FILL_KEY].as_str(), job.extra["tip"].as_str(), job.pin_host.as_deref(), job.env.len()), (Some("n"), Some(c.base.as_str()), Some("n"), 0), "main as its origin has it, not as a submitter says");
        assert_eq!(job.command[4..], ["", "test -p app", "build -p far", "check -p app -p lib"], "the words of the jobs that ended well");
        assert_eq!(look(now + 200 * MIN), Vec::<String>::new(), "one at a time");
        // It ended and enough jobs came since: due after two hours if main moved, after one when it failed.
        let at = |state: JobState, main: &str, min: u64, came: usize| {
            { let mut guard = r.store.lock().unwrap();
              let snap = guard.snapshot_mut();
              let others: Vec<String> = snap.jobs.values().filter(|j| j.job_id != first[0] && j.extra.contains_key(FILL_KEY)).map(|j| j.job_id.clone()).collect();
              for id in others { snap.jobs.remove(&id); }
              snap.jobs.get_mut(&first[0]).unwrap().state = state;
              for i in 0..USES_MIN { snap.jobs.remove(&format!("next{i}")); }
              for id in (0..came).map(|i| format!("next{i}")) {
                  let mut next = ran(&c, &id, 0, JobState::Succeeded, &["cargo", "test", "-p", "app"]);
                  next.created_ms = now + 43 * MIN;
                  snap.jobs.insert(id, next);
              } }
            stores(&r, &c, main);
            *r.engine.fill_looks.lock().unwrap() = Looks::default();
            look(now + min * MIN).len()
        };
        assert_eq!(at(JobState::Succeeded, &c.base, 130, USES_MIN), 0, "main stands where it stood");
        assert_eq!(at(JobState::Succeeded, &c.main, 130, USES_MIN - 1), 0, "fewer spare less than a folder costs");
        assert_eq!((at(JobState::Succeeded, &c.main, 110, USES_MIN), at(JobState::Failed, &c.main, 70, USES_MIN), at(JobState::Succeeded, &c.main, 130, USES_MIN)), (0, 1, 1));
        // Where main stands still: none after a build of it failed, one after the node refused to build at all.
        assert_eq!(at(JobState::Failed, &c.base, 70, USES_MIN), 0);
        r.store.lock().unwrap().snapshot_mut().jobs.get_mut(&first[0]).unwrap().exit_code = Some(125);
        assert_eq!((at(JobState::Failed, &c.base, 50, USES_MIN), at(JobState::Failed, &c.base, 110, USES_MIN)), (0, 1));
        // Nearly all jobs build through a script: none, until the project says the line.
        for i in 0..80 {
            let mut j = ran(&c, &format!("script{i}"), 0, JobState::Succeeded, &["bash", "build"]);
            j.created_ms = now + 43 * MIN;
            r.store.lock().unwrap().snapshot_mut().jobs.insert(j.job_id.clone(), j);
        }
        assert_eq!(at(JobState::Succeeded, &c.main, 130, USES_MIN), 0);
        set(&r, "shared_base", &json!({ "nodes": ["n"], "origin": ORIGIN, "fill": "bash build all" }));
        assert_eq!(at(JobState::Succeeded, &c.main, 130, USES_MIN), 1);
        assert!(r.store.lock().unwrap().snapshot().jobs.values().any(|j| j.job_id != first[0] && j.command.get(3..6) == Some(&["fabd-fill".to_owned(), "bash build all".to_owned(), "test -p app".to_owned()][..])));
        // A request that says it is one is a job like any other.
        let mut req: SubmitRequest = serde_json::from_value(json!({ "project": "p", "repo": "r", "command": ["cargo", "test"], "shared_fill": "n", "extra": { "shared_fill": "n" }, "min_cores": 1, "max_cores": 1 })).unwrap();
        req.workdir = Some(std::env::temp_dir().to_string_lossy().into_owned());
        assert!(req.shared_fill.is_none());
        let asked = r.engine.submit_job("alice", req).unwrap()["job"].as_str().unwrap().to_owned();
        assert!(!r.job(&asked).unwrap().extra.contains_key(FILL_KEY));
        for bad in [json!(true), json!(["n"]), json!({ "nodes": ["n"] }), json!({ "nodes": true, "origin": "--upload-pack=x" }), json!({ "nodes": 1, "origin": ORIGIN }), json!({ "nodes": true, "origin": ORIGIN, "fill": "" }),
            json!({ "origin": "https://ghp_token@h/r" }), json!({ "origin": ORIGIN, "branch": "--upload-pack=x" }), json!({ "origin": ORIGIN, "branch": "a..b" })] {
            assert!(SharedBase::of(Some(&json!({ "ci": { "shared_base": bad } }))).is_err(), "{bad}");
        }
    }
}
