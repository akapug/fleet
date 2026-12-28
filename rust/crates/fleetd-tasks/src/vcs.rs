
use crate::git::{Git, How, Ran};
use crate::kept::{Dep, Kept};
use crate::trunkgain::{self, Standing, Turn};
use crate::workgc::LandDoc;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

pub const ANCESTOR: &str = "ancestor";
pub const NOT_ANCESTOR: &str = "not-ancestor";
pub const UNKNOWN: &str = "unknown";
pub const PATCH_EQUIVALENT: &str = "patch-equivalent";
const LANDED_EQUIVALENT: &str = "landed-equivalent";
const LANDED_BY_ROW: &str = "landed-by-row";
const LANDED_BY_COMMIT: &str = "landed-by-commit";
const LANDED_BY_CONTENT: &str = "landed-by-content";
const UNSTARTED: &str = "unstarted";
pub const LANE_LANDED: &str = "landed";
/// The lane's tip is on no landedness proof: the first look read a trunk that does not hold it.
pub const LANE_UNLANDED: &str = "unlanded";
pub const LANE_UNSTARTED: &str = "unstarted";
const LANE_GONE: &str = "gone";
pub const LANE_UNKNOWN: &str = "unknown";
const RETIRABLE: [&str; 6] = [ANCESTOR, PATCH_EQUIVALENT, LANDED_EQUIVALENT, LANDED_BY_ROW, LANDED_BY_COMMIT, LANDED_BY_CONTENT];
const OWN_COMMIT: [&str; 4] = ["commit", "cherry-pick", "revert", "rebase (pick)"];
const BOOKKEEPING: [&str; 3] = ["branch: Created from ", "rebase (start)", "rebase (finish)"];
const FAST_FORWARD: &str = ": Fast-forward";
const RETIRED: [&str; 2] = ["refs/fab-retired/", "refs/fleet-retired/"];
const TRUNK_KEYS: [&str; 3] = ["fab.trunkref", "fab.trunkremote", "fab.trunkurl"];
const OLD_TRUNK_KEYS: [&str; 3] = ["fleet.trunkref", "fleet.trunkremote", "fleet.trunkurl"];
pub(crate) const SELECTION_ENV: [&str; 17] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS",
    "GIT_ALTERNATE_REFS", "GIT_REPLACE_REF_BASE",
];

/// The bounds the judge reads under ([CAPS]; a test passes its own).
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// The most commits a lane range is judged over.
    pub sequence: usize,
    /// The most trunk commits a patch twin is looked for among.
    pub twin_window: usize,
    pub cherry: usize,
}

/// What one patch-identity question may read: past 500 commits of a lane, or 10,000 of the trunk, the answer is UNKNOWN and
/// not a read that holds the board.
pub const CAPS: Caps = Caps { sequence: 500, twin_window: 10_000, cherry: 500 };


#[derive(Clone, Debug)]
pub struct Verdict {
    pub state: &'static str,
    pub proof: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordWord {
    /// The record holds the tip and did not take it out: landed.
    Landed,
    /// The record took the tip out of main again, or handed it in and has no answer yet: not landed.
    Unlanded,
    /// The record did not read, or its row is of another project: UNKNOWN, never git's guess.
    Unknown,
    /// The record does not name the tip: git's rules judge.
    Unmentioned,
}

impl RecordWord {
    fn word(self) -> &'static str {
        match self {
            RecordWord::Landed => "landed",
            RecordWord::Unlanded => "not-landed",
            RecordWord::Unknown => "unknown",
            RecordWord::Unmentioned => "unmentioned",
        }
    }
}

pub fn record_word(doc: &LandDoc, tip: &str, project: Option<&str>) -> RecordWord {
    if doc.unreadable {
        return RecordWord::Unknown;
    }
    // A tip handed in with no answer yet counts as not landed whichever project it waits in.
    if doc.waits.contains(tip) {
        return RecordWord::Unlanded;
    }
    match doc.rows.get(tip) {
        // A row of another project does not answer this checkout (fleet-demoxb-codex's counterexample): UNKNOWN, never git.
        Some(row) if project.is_some_and(|want| row.get("project").and_then(serde_json::Value::as_str).is_some_and(|have| have != want)) => RecordWord::Unknown,
        Some(row) if project.is_none() && row.get("project").and_then(serde_json::Value::as_str).is_some_and(|have| !have.is_empty()) => RecordWord::Unknown,
        Some(_) if doc.out.contains(tip) => RecordWord::Unlanded,
        Some(_) => RecordWord::Landed,
        None if doc.out.contains(tip) => RecordWord::Unlanded,
        None => RecordWord::Unmentioned,
    }
}

fn shadow_said_once(path: &Path, lane: &str, tip: &str) -> bool {
    // fail-open-allow: the shadow log is evidence for one day, never the answer: a file that will not read is a reason
    // to write the line, not to lose a difference that was never recorded.
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else {
        return true;
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return true;
    };
    !text.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).any(|l| {
        l.get("lane").and_then(serde_json::Value::as_str) == Some(lane) && l.get("tip").and_then(serde_json::Value::as_str) == Some(tip)
    })
}

fn write_shadow_line(path: &Path, lane: &str, tip: &str, git_state: &str, record: RecordWord) {
    let line = serde_json::json!({"at": crate::clock::iso(crate::clock::now()), "lane": lane, "tip": tip, "git": git_state, "record": record.word()});
    // fail-open-allow: the shadow line is evidence for one day, never the answer: a file that will not open writes nothing.
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = serde_json::to_string(&line).map(|mut s| {
            s.push('\n');
            std::io::Write::write_all(&mut file, s.as_bytes())
        });
    }
}

pub(crate) fn full_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha_like(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn trunk_ref_full(short: &str) -> Option<String> {
    let name = short.trim();
    if name.is_empty() {
        return None;
    }
    for (prefix, namespace) in [("refs/", ""), ("origin/", "refs/remotes/"), ("heads/", "refs/"), ("remotes/", "refs/"), ("", "refs/heads/")] {
        if name.starts_with(prefix) {
            return Some(format!("{namespace}{name}"));
        }
    }
    None
}

fn config_key(name: &str) -> String {
    match name.split_once('.') {
        None => name.to_lowercase(),
        Some((first, rest)) => match rest.rfind('.') {
            None => format!("{}.{}", first.to_lowercase(), rest.to_lowercase()),
            Some(last) => format!("{}.{}.{}", first.to_lowercase(), &rest[..last], rest[last + 1..].to_lowercase()),
        },
    }
}

type Declared = (Option<String>, Option<String>, Option<String>);

/// One repository, as the board reads it: its shared checkout and common dir, through the kept answers.
pub struct Repo<'a> {
    pub kept: &'a mut Kept,
    pub git: &'a Git,
    /// `work.trunk_index_timeout_s`: the trunk's message walk.
    pub walk_git: &'a Git,
    pub root: PathBuf,
    pub common: PathBuf,
    pub caps: Caps,
    pub watch_max: usize,
    deps: Option<Vec<Dep>>,
    messages: Option<Messages>,
    /// A question git did not answer (stopped, or an error) since the lane in hand was begun: what is judged past it is
    /// said, and never kept.
    unread: bool,
}

/// The trunk's land and revert messages, read once per board and extended incrementally across trunk advances.
#[derive(Clone)]
struct Messages {
    trunk_sha: String,
    lands: HashMap<String, Vec<String>>,
    reverts: HashMap<String, Vec<String>>,
}

impl Messages {
    fn approx_bytes(&self) -> usize {
        let map_bytes = |m: &HashMap<String, Vec<String>>| -> usize {
            m.iter().map(|(k, v)| k.len() + v.iter().map(|s| s.len() + 24).sum::<usize>() + 48).sum()
        };
        self.trunk_sha.len() + map_bytes(&self.lands) + map_bytes(&self.reverts)
    }
}

const TRUNK_MESSAGES_CAP: usize = 16;

struct CachedTrunkMessages {
    ground: String,
    messages: Messages,
    touched: Instant,
}

static TRUNK_MESSAGES_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedTrunkMessages>>> = OnceLock::new();

fn trunk_messages_cache() -> &'static Mutex<HashMap<PathBuf, CachedTrunkMessages>> {
    TRUNK_MESSAGES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "tasks.vcs.trunk_messages",
                "vcs.rs:TRUNK_MESSAGES_CACHE",
                "incremental trunk land/revert message index per repository",
            )
            .bound(TRUNK_MESSAGES_CAP);
            let Some(held) = TRUNK_MESSAGES_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, map| {
                let bytes: usize = map.iter().map(|(k, v)| {
                    k.as_os_str().len() + v.ground.len() + v.messages.approx_bytes() + 128
                }).sum();
                r.entries(map.len()).bytes(bytes as u64)
            })])
        });
        Mutex::new(HashMap::new())
    })
}

fn store_trunk_messages(common: &Path, ground: String, messages: Messages) {
    let mut guard = trunk_messages_cache().lock().unwrap_or_else(|e| e.into_inner());
    if !guard.contains_key(common) && guard.len() >= TRUNK_MESSAGES_CAP {
        if let Some(oldest) = guard.iter().min_by_key(|(_, v)| v.touched).map(|(k, _)| k.clone()) {
            guard.remove(&oldest);
        }
    }
    guard.insert(common.to_path_buf(), CachedTrunkMessages { ground, messages, touched: Instant::now() });
}

type MessageMaps = (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>);

fn parse_trunk_messages(out: &str) -> Option<MessageMaps> {
    let mut lands: HashMap<String, Vec<String>> = HashMap::new();
    let mut reverts: HashMap<String, Vec<String>> = HashMap::new();
    for record in out.split('\x1e') {
        let record = record.trim_matches('\n');
        if record.is_empty() {
            continue;
        }
        let parts: Vec<&str> = record.splitn(3, '\0').collect();
        if parts.len() != 3 || parts[0].len() != 40 || !full_sha(parts[0]) {
            return None;
        }
        let sha = parts[0].to_owned();
        if let Some(tip) = land_subject(parts[1]) {
            let have = lands.entry(tip).or_default();
            if !have.contains(&sha) {
                have.push(sha.clone());
            }
        }
        let mut seen = BTreeSet::new();
        let mut rest = parts[2];
        while let Some(at) = rest.find("This reverts commit ") {
            rest = &rest[at + "This reverts commit ".len()..];
            let cand: String = rest.chars().take(40).collect();
            if cand.len() == 40 && full_sha(&cand) && seen.insert(cand.clone()) {
                reverts.entry(cand).or_default().push(sha.clone());
            }
        }
    }
    Some((lands, reverts))
}

fn prepend_index(target: &mut HashMap<String, Vec<String>>, delta: HashMap<String, Vec<String>>) {
    for (key, mut fresh) in delta {
        let existing = target.entry(key).or_default();
        for sha in existing.drain(..) {
            if !fresh.contains(&sha) {
                fresh.push(sha);
            }
        }
        *existing = fresh;
    }
}

impl<'a> Repo<'a> {
    pub fn new(kept: &'a mut Kept, git: &'a Git, walk_git: &'a Git, root: PathBuf, common: PathBuf, caps: Caps, watch_max: usize) -> Repo<'a> {
        Repo { kept, git, walk_git, root, common, caps, watch_max, deps: None, messages: None, unread: false }
    }

    /// A repository read in `cwd`, kept on the narrowest exact dependency set for `args` (falling back to `repo_deps`).
    pub fn read(&mut self, cwd: &Path, args: &[&str], how: How) -> Ran {
        let (deps, common, limit, git) = (&mut self.deps, &self.common, self.watch_max, self.git);
        let ran = if is_immutable_sha_query(args) {
            self.kept.run_fixed(git, common, cwd, args, How { read: true, ..how })
        } else {
            self.kept.run(git, cwd, args, || scoped_repo_deps(deps, common, cwd, args, limit), How { read: true, ..how })
        };
        self.unread |= !matches!(ran.code, 0 | 1) || (args.first() == Some(&"merge-tree") && !crate::kept::answered(args, &ran));
        ran
    }

    pub fn text(&mut self, args: &[&str]) -> Ran {
        let root = self.root.clone();
        self.read(&root, args, How::default())
    }

    /// A repository read whose output is kept whole (NUL-framed porcelain).
    pub fn text_raw(&mut self, args: &[&str]) -> Ran {
        let root = self.root.clone();
        self.read(&root, args, How { raw: true, ..How::default() })
    }

    pub fn ancestry(&mut self, tip: &str, reference: &str) -> &'static str {
        match self.text(&["merge-base", "--is-ancestor", "--end-of-options", tip, reference]).code {
            0 => ANCESTOR,
            1 => NOT_ANCESTOR,
            _ => UNKNOWN,
        }
    }

    fn base_branch(&mut self) -> String {
        if self.text(&["rev-parse", "--verify", "-q", "refs/heads/main"]).ok() {
            return "main".into();
        }
        let head = self.text(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]);
        let prefix = "refs/remotes/origin/";
        if head.ok() && head.out.starts_with(prefix) && head.out.len() > prefix.len() && head.out.lines().count() == 1 {
            return head.out[prefix.len()..].to_owned();
        }
        for r in ["refs/heads/master", "refs/remotes/origin/master"] {
            if self.text(&["rev-parse", "--verify", "-q", r]).ok() {
                return "master".into();
            }
        }
        "main".into()
    }

    fn declaration_values(&mut self) -> Result<BTreeMap<&'static str, (i32, String)>, String> {
        let root = self.root.clone();
        let listed = self.read(&root, &["config", "--local", "-z", "--list"], How { raw: true, unset: &SELECTION_ENV, ..How::default() });
        let mut held: HashMap<String, Vec<String>> = HashMap::new();
        if listed.ok() {
            for record in listed.out.split('\0').filter(|r| !r.is_empty()) {
                let (name, value) = record.split_once('\n').unwrap_or((record, ""));
                held.entry(config_key(name)).or_default().push(value.to_owned());
            }
        } else {
            for key in TRUNK_KEYS.iter().chain(OLD_TRUNK_KEYS.iter()) {
                let one = self.read(&root, &["config", "--local", "--get-all", key], How { raw: true, unset: &SELECTION_ENV, ..How::default() });
                match one.code {
                    0 => {
                        held.insert(config_key(key), one.out.strip_suffix('\n').unwrap_or(&one.out).split('\n').map(str::to_owned).collect());
                    }
                    1 if one.out.is_empty() && one.err.is_empty() => {}
                    rc => return Err(format!("declared trunk config unreadable ({key}): {}", if one.err.is_empty() { format!("Git returned {rc}") } else { one.err })),
                }
            }
        }
        let pick = |keys: &[&'static str; 3]| -> BTreeMap<&'static str, (i32, String)> {
            TRUNK_KEYS
                .iter()
                .zip(keys.iter())
                .map(|(name, key)| match held.get(&config_key(key)) {
                    Some(values) => (*name, (0, values.iter().map(|v| format!("{v}\n")).collect())),
                    None => (*name, (1, String::new())),
                })
                .collect()
        };
        let current = pick(&TRUNK_KEYS);
        if current.values().any(|(rc, out)| *rc != 1 || !out.is_empty()) {
            return Ok(current);
        }
        Ok(pick(&OLD_TRUNK_KEYS))
    }

    pub fn declaration(&mut self) -> Result<(Option<String>, Option<String>), String> {
        let values = self.declaration_values()?;
        let mut one = BTreeMap::new();
        for (key, (rc, out)) in &values {
            let lines: Option<Vec<&str>> = (*rc == 0).then(|| {
                let mut l: Vec<&str> = out.split('\n').collect();
                l.pop();
                l
            });
            if let Some(lines) = &lines {
                if lines.len() != 1 {
                    return Err(format!("{key} is ambiguous: it holds {} values", lines.len()));
                }
            }
            one.insert(*key, lines.map(|l| l[0].trim().to_owned()));
        }
        let reference = one.get("fab.trunkref").cloned().flatten();
        let remote = one.get("fab.trunkremote").cloned().flatten();
        if reference.as_deref().is_none_or(str::is_empty) && remote.is_none() {
            return Ok((None, None));
        }
        let (mut branch, mut named) = (None, None);
        if let Some(r) = reference.as_deref().filter(|r| !r.is_empty()) {
            if let Some(b) = r.strip_prefix("refs/heads/") {
                branch = Some(b.to_owned());
            } else if let Some(rest) = r.strip_prefix("refs/remotes/") {
                let (n, b) = rest.split_once('/').unwrap_or((rest, ""));
                named = Some(n.to_owned());
                branch = Some(b.to_owned());
            } else if !r.contains('/') && !r.starts_with("refs") {
                branch = Some(r.to_owned());
            }
            let ok = branch.as_deref().is_some_and(|b| !b.is_empty())
                && self.text(&["check-ref-format", &format!("refs/heads/{}", branch.clone().unwrap_or_default())]).ok();
            if !ok {
                return Err(format!("fab.trunkRef {} names no branch (want refs/heads/BRANCH)", crate::text::repr(r)));
            }
        }
        let remote = remote.map(|r| if r.is_empty() || r == "." { ".".to_owned() } else { r });
        Ok((Some(remote.or(named).unwrap_or_else(|| "origin".into())), branch))
    }

    pub fn trunk_ref(&mut self) -> Result<String, String> {
        let base = self.base_branch();
        let mut local = "refs/heads/main".to_owned();
        if base != "main" && self.text(&["check-ref-format", &format!("refs/heads/{base}")]).ok() {
            local = format!("refs/heads/{base}");
        }
        let (declared_remote, declared_branch) =
            self.declaration().map_err(|e| format!("the trunk declaration could not be read ({e})"))?;
        let declared = declared_remote.is_some();
        let remote_name = match &declared_remote {
            Some(r) => {
                if let Some(b) = &declared_branch {
                    local = format!("refs/heads/{b}");
                }
                if r == "." { String::new() } else { r.clone() }
            }
            None => "origin".into(),
        };
        let remote = if remote_name.is_empty() { local.clone() } else { format!("refs/remotes/{remote_name}/{}", &local["refs/heads/".len()..]) };
        if !self.text(&["check-ref-format", &remote]).ok() {
            return Err("fab.trunkremote does not name a valid tracking ref".into());
        }
        let mut selected = remote.clone();
        if !declared && !self.text(&["show-ref", "--verify", "--quiet", &remote]).ok() {
            let remotes = self.text(&["remote"]);
            if remotes.ok() && remotes.out.is_empty() {
                selected = local;
            }
        }
        let short = self.text(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", &selected]);
        Ok(if short.ok() && !short.out.is_empty() && short.out.lines().count() == 1 && trunk_ref_full(&short.out).as_deref() == Some(&selected) {
            short.out
        } else {
            selected
        })
    }

    fn declared_trunk(&mut self) -> Result<Declared, String> {
        let (remote, branch) = self.declaration()?;
        let Some(remote) = remote else {
            return Ok((None, None, Some("no trunk authority is declared (git config fab.trunkRef / fab.trunkRemote)".into())));
        };
        let branch = match branch {
            Some(b) => b,
            None => self.base_branch(),
        };
        let tracking = if remote == "." { format!("refs/heads/{branch}") } else { format!("refs/remotes/{remote}/{branch}") };
        if !crate::git::has_git_bin_override() {
            if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&self.root, &tracking) {
                if sha.len() == 40 && full_sha(&sha) {
                    return Ok((Some(sha), Some(tracking), None));
                }
            }
        }
        let root = self.root.clone();
        let got = self.read(&root, &["rev-parse", "--verify", "-q", &tracking], How { unset: &SELECTION_ENV, ..How::default() });
        if !got.ok() || !(got.out.len() == 40 && full_sha(&got.out)) {
            let first = got.err.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_owned();
            return Ok((None, Some(tracking.clone()), Some(format!("{tracking} does not read ({first})"))));
        }
        Ok((Some(got.out), Some(tracking), None))
    }

    pub fn trunk_read(&mut self, check: bool) -> Result<(String, Option<(String, String)>), String> {
        let root = self.root.display().to_string();
        let q = |s: &str| shlex_quote(s);
        let (sha, tracking, why) = self.declared_trunk().map_err(|e| e.to_string())?;
        if let Some(tracking) = tracking {
            let why = why.unwrap_or_default();
            if tracking.starts_with("refs/heads/") {
                let blind = (sha.is_none() && check).then(|| {
                    (format!("the declared trunk {tracking} does not read here ({why})"), format!("git -C {} show-ref --verify {}", q(&root), q(&tracking)))
                });
                return Ok((tracking, blind));
            }
            let rest = tracking["refs/remotes/".len()..].to_owned();
            let reference = if trunk_ref_full(&rest).as_deref() == Some(tracking.as_str()) { rest.clone() } else { format!("remotes/{rest}") };
            if sha.is_some() || !check {
                return Ok((reference, None));
            }
            let remote = self.trunk_remote().0;
            return Ok((
                reference,
                Some((format!("the declared trunk {tracking} does not read here ({why})"), format!("git -C {} fetch {}", q(&root), q(remote.as_deref().unwrap_or("<remote>"))))),
            ));
        }
        let reference = self.trunk_ref()?;
        if !check {
            return Ok((reference, None));
        }
        let full = trunk_ref_full(&reference).unwrap_or_else(|| reference.clone());
        let declare = format!("git -C {0} config --local fab.trunkRef refs/heads/<branch> && git -C {0} config --local fab.trunkRemote <remote, or . for none>", q(&root));
        let mut remote = None;
        if full.starts_with("refs/remotes/") {
            let listed = self.text(&["remote"]);
            if !listed.ok() {
                let first = first_line(&listed.err);
                return Ok((reference, Some((format!("the remotes could not be listed ({}), so whether {full} belongs to a configured remote is UNKNOWN", if first.is_empty() { format!("rc {}", listed.code) } else { first }), format!("git -C {} remote -v", q(&root))))));
            }
            let names: Vec<String> = listed.out.split_whitespace().map(str::to_owned).collect();
            remote = names.iter().find(|n| full.starts_with(&format!("refs/remotes/{n}/"))).cloned();
            if remote.is_none() {
                return Ok((reference, Some((format!("no trunk is declared (git config fab.trunkRef / fab.trunkRemote), and the fallback trunk {full} belongs to no configured remote (remotes: {}), so it is a leftover snapshot nothing fetches", if names.is_empty() { "none".to_owned() } else { names.join(", ") }), declare))));
            }
        }
        if !self.text(&["rev-parse", "--verify", "-q", &format!("{full}^{{commit}}")]).ok() {
            let next = match &remote {
                Some(r) => format!("git -C {} fetch {}", q(&root), r),
                None => declare,
            };
            return Ok((reference, Some((format!("no trunk is declared (git config fab.trunkRef / fab.trunkRemote), and the fallback trunk {full} does not read here"), next))));
        }
        Ok((reference, None))
    }

    fn trunk_remote(&mut self) -> (Option<String>, Option<String>) {
        let Ok(values) = self.declaration_values() else {
            return (None, Some("the repository trunk declaration could not be read".into()));
        };
        let (rc, out) = values.get("fab.trunkremote").cloned().unwrap_or((1, String::new()));
        let lines: Vec<&str> = if rc == 0 { out.lines().collect() } else { Vec::new() };
        if rc == 0 && (lines.len() != 1 || lines[0].is_empty()) {
            return (None, Some("fab.trunkRemote is empty or ambiguous".into()));
        }
        if lines.len() == 1 && lines[0] != "." {
            return (Some(lines[0].to_owned()), None);
        }
        let remotes = self.text(&["remote"]);
        if remotes.ok() && remotes.out.trim().is_empty() {
            return (None, None);
        }
        if !remotes.ok() {
            return (None, Some(format!("the remotes could not be listed ({})", first_line(if remotes.err.is_empty() { "git remote failed" } else { &remotes.err }))));
        }
        (None, Some(format!("no trunk remote is declared (git config fab.trunkRemote reads {})", if lines.is_empty() { "nothing".to_owned() } else { lines.join(", ") })))
    }

    pub fn fetch_trunk_once(&mut self) -> Result<(), String> {
        let remote = match self.declaration().map_err(|e| format!("the trunk declaration could not be read ({e})"))? {
            (Some(r), _) if r != "." => r,
            _ => {
                let listed = self.text(&["remote"]);
                if !listed.ok() {
                    return Err(format!("the remotes could not be listed ({})", first_line(&listed.err)));
                }
                let names: Vec<&str> = listed.out.split_whitespace().collect();
                match names.iter().find(|n| **n == "origin").copied().or_else(|| names.first().copied()) {
                    Some(r) => r.to_owned(),
                    None => return Ok(()),
                }
            }
        };
        let got = self.git.run_remote(&self.root, &["fetch", remote.as_str()]);
        if got.ok() {
            Ok(())
        } else {
            Err(format!("git fetch {remote} did not read ({})", first_line(&got.err)))
        }
    }

    pub fn ahead_behind(&mut self, base: &str, tip: &str, cwd: Option<&Path>) -> Option<(String, String)> {
        let at = cwd.map(Path::to_path_buf).unwrap_or_else(|| self.root.clone());
        let base_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&self.root, base).unwrap_or_default();
        let tip_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&at, tip).unwrap_or_default();
        let cache_common = self.common.clone();
        let (behind, ahead) = fleetd_infra::revlist_cache::count_left_right(&cache_common, &base_sha, &tip_sha, || {
            let got = if let Some(room) = cwd {
                // A branchless room's HEAD is its own: the read rests on its gitdir too.
                let (deps, common, limit, git) = (&mut self.deps, &self.common, self.watch_max, self.git);
                let own = || {
                    let mut all = repo_deps(deps, common, limit);
                    all.extend(gitdir_of(room).map(Dep::Dir));
                    all
                };
                self.kept.run(git, &at, &["rev-list", "--left-right", "--count", "--end-of-options", &format!("{base}...{tip}")], own, How { read: true, ..How::default() })
            } else {
                self.read(&at, &["rev-list", "--left-right", "--count", "--end-of-options", &format!("{base}...{tip}")], How::default())
            };
            if !got.ok() || !got.out.contains('\t') {
                return Err("git rev-list failed".to_owned());
            }
            let (behind, ahead) = got.out.split_once('\t').ok_or_else(|| "git rev-list printed no counts".to_owned())?;
            let b = behind.trim().parse::<u64>().map_err(|_| "git rev-list printed no count".to_owned())?;
            let a = ahead.trim().parse::<u64>().map_err(|_| "git rev-list printed no count".to_owned())?;
            Ok((b, a))
        })
        .ok()?;
        Some((behind.to_string(), ahead.to_string()))
    }

    pub fn ahead_behind_batch(&mut self, base: &str, tips: &BTreeSet<String>) -> HashMap<String, (String, String)> {
        let mut counts = HashMap::new();
        if tips.is_empty() || base.contains(['(', ')', '%', '\r', '\n', '\0']) {
            return counts;
        }
        let base_sha = self.text(&["rev-parse", "--verify", "--end-of-options", &format!("{base}^{{commit}}")]);
        if !base_sha.ok() || !full_sha(&base_sha.out.to_lowercase()) {
            return counts;
        }
        let tip_refs = |tip: &str| [format!("refs/{tip}"), format!("refs/tags/{tip}"), format!("refs/heads/{tip}"), format!("refs/remotes/{tip}"), format!("refs/remotes/{tip}/HEAD")];
        let mut patterns: BTreeSet<String> = BTreeSet::new();
        for tip in tips {
            patterns.insert(tip.clone());
            patterns.extend(tip_refs(tip));
        }
        let format = format!("--format=%(refname)%09%(ahead-behind:{})", base_sha.out);
        let mut args: Vec<&str> = vec!["for-each-ref", &format];
        let named = tips.iter().all(|t| !t.starts_with('-') && !t.contains(['*', '?', '[', '\\']));
        if named {
            args.push("--");
            args.extend(patterns.iter().map(String::as_str));
        }
        let listed = self.text_raw(&args);
        if !listed.ok() {
            return counts;
        }
        let mut refs: HashMap<String, Option<(String, String)>> = HashMap::new();
        for line in listed.out.strip_suffix('\n').unwrap_or(&listed.out).split('\n').filter(|l| !l.is_empty()) {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != 2 || refs.contains_key(fields[0]) {
                return HashMap::new();
            }
            if fields[1].is_empty() {
                refs.insert(fields[0].to_owned(), None);
                continue;
            }
            let Some((ahead, behind)) = fields[1].split_once(' ') else { return HashMap::new() };
            if !ahead.bytes().all(|b| b.is_ascii_digit()) || !behind.bytes().all(|b| b.is_ascii_digit()) || ahead.is_empty() || behind.is_empty() {
                return HashMap::new();
            }
            refs.insert(fields[0].to_owned(), Some((behind.to_owned(), ahead.to_owned())));
        }
        let gitdir_has = |tip: &str| self.common.join(tip).exists();
        for tip in tips {
            let matches: Vec<String> = std::iter::once(tip.clone()).chain(tip_refs(tip)).filter(|r| refs.contains_key(r)).collect();
            let hexish = tip.len() >= 4 && tip.bytes().all(|b| b.is_ascii_hexdigit());
            if matches == [format!("refs/heads/{tip}")] && tip != "@" && !hexish && !gitdir_has(tip) {
                if let Some(Some(c)) = refs.get(&matches[0]) {
                    counts.insert(tip.clone(), c.clone());
                }
            }
        }
        counts
    }

    fn fork_point(&mut self, one: &str, other: &str) -> Option<String> {
        let got = self.text(&["merge-base", "--all", "--end-of-options", one, other]);
        let found: Vec<&str> = if got.ok() { got.out.split_whitespace().collect() } else { Vec::new() };
        (found.len() == 1 && full_sha(found[0])).then(|| found[0].to_owned())
    }

    fn landed_state(&mut self, tip: &str, reference: &str) -> &'static str {
        self.landed_state_hinted(tip, reference, None)
    }

    fn landed_state_hinted(&mut self, tip: &str, reference: &str, ahead_hint: Option<u64>) -> &'static str {
        let ahead_u64 = if let Some(ahead) = ahead_hint {
            if ahead == 0 {
                return ANCESTOR;
            }
            ahead
        } else {
            let anc = self.ancestry(tip, reference);
            if anc != NOT_ANCESTOR {
                return anc;
            }
            let ref_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&self.root, reference).unwrap_or_default();
            let tip_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&self.root, tip).unwrap_or_default();
            let cache_common = self.common.clone();
            match fleetd_infra::revlist_cache::count_one_way(&cache_common, &ref_sha, &tip_sha, || {
                let count = self.text(&["rev-list", "--count", "--end-of-options", &format!("{reference}..{tip}")]);
                count.ok().then(|| count.out.parse::<u64>().ok()).flatten().ok_or_else(|| "git rev-list failed".to_owned())
            }) {
                Ok(n) => n,
                Err(_) => return UNKNOWN,
            }
        };
        let Ok(ahead) = usize::try_from(ahead_u64) else { return UNKNOWN };
        if ahead == 0 || ahead > self.caps.cherry {
            return UNKNOWN;
        }
        let cherry = self.text(&["cherry", "--end-of-options", reference, tip]);
        if !cherry.ok() {
            return UNKNOWN;
        }
        let lines: Vec<&str> = cherry.out.split('\n').filter(|l| !l.trim().is_empty()).collect();
        if lines.len() != ahead {
            return self.merge_range_state(tip, reference);
        }
        let mut signs = BTreeSet::new();
        for line in lines {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() != 2 || !["+", "-"].contains(&parts[0]) || !sha_like(parts[1]) {
                return UNKNOWN;
            }
            signs.insert(parts[0]);
        }
        if signs != BTreeSet::from(["-"]) {
            return NOT_ANCESTOR;
        }
        if !self.range_has_no_empty_commit(reference, tip) || !self.range_is_verbatim_identical(reference, tip) {
            return UNKNOWN;
        }
        PATCH_EQUIVALENT
    }

    fn merge_range_state(&mut self, tip: &str, reference: &str) -> &'static str {
        match self.lane_accounting(tip, reference) {
            Accounting::Unmatched => NOT_ANCESTOR,
            Accounting::Accounted { matched, empty } if matched && !empty => PATCH_EQUIVALENT,
            _ => UNKNOWN,
        }
    }

    fn range_has_no_empty_commit(&mut self, reference: &str, tip: &str) -> bool {
        let got = self.text(&["log", "--no-merges", "--format=%x00%H", "--name-only", "--end-of-options", &format!("{reference}..{tip}")]);
        if !got.ok() {
            return false;
        }
        let records: Vec<&str> = got.out.split('\0').filter(|r| !r.trim().is_empty()).collect();
        !records.is_empty()
            && records.iter().all(|r| {
                let body: Vec<&str> = r.trim().split('\n').collect();
                body.len() >= 2 && body[1..].iter().any(|l| !l.trim().is_empty())
            })
    }

    fn range_is_verbatim_identical(&mut self, reference: &str, tip: &str) -> bool {
        let base = self.text(&["merge-base", "--end-of-options", reference, tip]);
        if !base.ok() || base.out.is_empty() {
            return false;
        }
        let Some(mine) = self.verbatim_ids(&format!("{}..{tip}", base.out)) else { return false };
        let Some(theirs) = self.verbatim_ids(&format!("{}..{reference}", base.out)) else { return false };
        mine.is_subset(&theirs)
    }

    fn verbatim_ids(&mut self, range: &str) -> Option<BTreeSet<String>> {
        let listed = self.text(&["rev-list", "--no-merges", "--end-of-options", range]);
        let commits: Vec<String> = listed.ok().then(|| listed.out.split_whitespace().map(str::to_owned).collect())?;
        let set: BTreeSet<String> = self.patch_ids(&commits, "--verbatim")?.into_values().collect();
        (!set.is_empty()).then_some(set)
    }

    fn patch_ids(&mut self, commits: &[String], mode: &str) -> Option<HashMap<String, String>> {
        let named: BTreeSet<&str> = commits.iter().map(String::as_str).collect();
        let named: Vec<&str> = named.into_iter().collect();
        let (generation, held) = self.kept.facts(&self.common, mode, &named);
        let mut out = HashMap::new();
        let mut unread = Vec::new();
        for (commit, id) in named.iter().zip(held) {
            match id {
                Some(id) if id.is_empty() => {}
                Some(id) => {
                    out.insert((*commit).to_owned(), id);
                }
                None => unread.push(*commit),
            }
        }
        if unread.is_empty() {
            return Some(out);
        }
        let read = self.render_patch_ids(&unread, mode)?;
        let facts = unread.iter().map(|c| ((*c).to_owned(), read.get(*c).cloned().unwrap_or_default())).collect();
        self.kept.learn(&self.common, mode, generation, facts);
        out.extend(read);
        Some(out)
    }

    fn render_patch_ids(&mut self, commits: &[&str], mode: &str) -> Option<HashMap<String, String>> {
        let args = [&trunkgain::PATCHES[..], &["--pretty=format:commit %H"], commits].concat();
        self.kept.started += 2;
        let ids = self.git.pipe_read(&self.root, &args, &["patch-id", mode]);
        if !ids.ok() {
            self.unread = true;
            return None;
        }
        if ids.out.is_empty() {
            return Some(HashMap::new());
        }
        trunkgain::patch_ids(&ids.out)
    }

    fn twin_window(&mut self, window: &[String], commits: &[String]) -> Result<HashMap<String, String>, String> {
        if commits.is_empty() {
            return Ok(HashMap::new());
        }
        let mut args: Vec<&str> = vec!["log", "--no-walk=unsorted", "--no-renames", "--name-only", "-z", "--format="];
        args.extend(commits.iter().map(String::as_str));
        let named = self.text(&args);
        let paths: BTreeSet<String> = if named.ok() { named.out.split('\0').map(|n| n.trim_matches('\n').to_owned()).filter(|n| !n.is_empty()).collect() } else { BTreeSet::new() };
        if paths.is_empty() {
            return Err("the paths the range touches could not be read".into());
        }
        let literal: Vec<String> = paths.iter().map(|p| format!(":(literal){p}")).collect();
        let mut args: Vec<&str> = vec!["rev-list", "--no-merges", "--full-history"];
        args.extend(window.iter().map(String::as_str));
        args.push("--");
        args.extend(literal.iter().map(String::as_str));
        let listed = self.text(&args);
        let listed: Option<Vec<String>> = listed.ok().then(|| listed.out.split_whitespace().map(str::to_owned).collect());
        let Some(listed) = listed.filter(|l: &Vec<String>| l.iter().all(|c| full_sha(c))) else {
            return Err("the trunk window could not be listed".into());
        };
        if listed.len() > self.caps.twin_window {
            return Err(format!("the trunk window holds {} commits touching the range's paths, over the {} this question is bounded to", listed.len(), self.caps.twin_window));
        }
        if listed.is_empty() {
            return Ok(HashMap::new());
        }
        self.patch_ids(&listed, "--stable").ok_or_else(|| "the trunk window's patch ids could not be read".into())
    }

    fn lane_accounting(&mut self, tip: &str, trunk: &str) -> Accounting {
        if !full_sha(tip) || !full_sha(trunk) {
            return Accounting::Unknown;
        }
        let listed = self.text(&["rev-list", "--reverse", "--topo-order", "--parents", &format!("{trunk}..{tip}")]);
        let rows: Option<Vec<Vec<String>>> = listed.ok().then(|| listed.out.lines().map(|l| l.split_whitespace().map(str::to_owned).collect()).collect());
        let Some(rows) = rows.filter(|r: &Vec<Vec<String>>| r.iter().all(|row| row.iter().all(|s| full_sha(s)))) else { return Accounting::Unknown };
        if rows.is_empty() {
            return Accounting::Unknown;
        }
        if rows.len() > self.caps.sequence {
            return Accounting::Unknown;
        }
        let mine: BTreeSet<&String> = rows.iter().map(|r| &r[0]).collect();
        let bases: BTreeSet<String> = rows.iter().filter(|r| r.len() > 1 && !mine.contains(&r[1])).map(|r| r[1].clone()).collect();
        if bases.is_empty() {
            return Accounting::Unknown;
        }
        let plain: Vec<String> = rows.iter().filter(|r| r.len() <= 2).map(|r| r[0].clone()).collect();
        let mut bad = false;
        for r in rows.iter().filter(|r| r.len() > 2) {
            if r.len() > 3 {
                bad = true;
                continue;
            }
            let merged = self.text(&["merge-tree", "--write-tree", &r[1], &r[2]]);
            let clean = if merged.code == 0 || merged.code == 1 { merged.out.split('\n').next().unwrap_or("").trim().to_owned() } else { String::new() };
            let tree = self.text(&["rev-parse", "--verify", &format!("{}^{{tree}}", r[0])]);
            if !full_sha(&clean) || !tree.ok() || !full_sha(tree.out.trim()) {
                return Accounting::Unknown;
            }
            if merged.code != 0 || clean != tree.out.trim() {
                bad = true;
            }
        }
        let ids = if plain.is_empty() {
            HashMap::new()
        } else {
            match self.patch_ids(&plain, "--stable") {
                Some(ids) => ids,
                None => return Accounting::Unknown,
            }
        };
        let mut empty = false;
        for c in &plain {
            if ids.contains_key(c) {
                continue;
            }
            let tree = self.text(&["diff-tree", "--no-commit-id", "-r", "--root", c]);
            if !tree.ok() || !tree.out.is_empty() {
                return Accounting::Unknown;
            }
            empty = true;
        }
        let mut window = vec![trunk.to_owned()];
        window.extend(bases.iter().map(|b| format!("^{b}")));
        let carried: Vec<String> = plain.iter().filter(|c| ids.contains_key(*c)).cloned().collect();
        let theirs = match self.twin_window(&window, &carried) {
            Ok(t) => t,
            Err(_) => return Accounting::Unknown,
        };
        let mut free: HashMap<String, Vec<String>> = HashMap::new();
        let mut order: Vec<(&String, &String)> = theirs.iter().collect();
        order.sort();
        for (sha, pid) in order {
            free.entry(pid.clone()).or_default().push(sha.clone());
        }
        let mut pairs = Vec::new();
        for c in &plain {
            let Some(pid) = ids.get(c) else { continue };
            match free.get_mut(pid).filter(|f| !f.is_empty()) {
                Some(found) => pairs.push((c.clone(), found.remove(0))),
                None => bad = true,
            }
        }
        if !pairs.is_empty() {
            let both: Vec<String> = pairs.iter().flat_map(|(a, b)| [a.clone(), b.clone()]).collect();
            let Some(exact) = self.patch_ids(&both, "--verbatim") else { return Accounting::Unknown };
            if pairs.iter().any(|(c, t)| !exact.contains_key(c) || exact.get(c) != exact.get(t)) {
                bad = true;
            }
        }
        if bad {
            return Accounting::Unmatched;
        }
        Accounting::Accounted { matched: !pairs.is_empty(), empty }
    }

    fn reflog_biography(&mut self, branch: &str) -> Option<(Option<String>, Vec<String>, bool)> {
        let got = self.text(&["reflog", "show", "--format=%H %gs", "--end-of-options", branch]);
        if !got.ok() {
            return None;
        }
        let rows: Vec<(&str, &str)> = got.out.lines().filter(|l| !l.trim().is_empty()).map(|l| l.split_once(' ').unwrap_or((l, ""))).collect();
        let created = rows.iter().find(|(_, w)| w.starts_with(BOOKKEEPING[0])).map(|(s, _)| s.to_string());
        let own: Vec<String> = rows.iter().filter(|(_, w)| OWN_COMMIT.iter().any(|o| w.starts_with(o))).map(|(s, _)| s.to_string()).collect();
        let only = rows
            .iter()
            .filter(|(_, w)| !OWN_COMMIT.iter().any(|o| w.starts_with(o)))
            .all(|(_, w)| BOOKKEEPING.iter().any(|b| w.starts_with(b)) || w.ends_with(FAST_FORWARD));
        Some((created, own, only))
    }

    fn authored_at(&mut self, branch: &str, tip: &str) -> Option<(Option<bool>, Option<String>)> {
        let (created, own, only) = self.reflog_biography(branch)?;
        let created = created?;
        if own.is_empty() {
            return only.then_some((Some(false), None));
        }
        let got = self.text(&["rev-list", tip, &format!("^{created}")]);
        if !got.ok() {
            return None;
        }
        let reached: BTreeSet<&str> = got.out.split_whitespace().collect();
        if own.iter().any(|s| reached.contains(s.as_str())) {
            return Some((Some(true), None));
        }
        Some((None, Some(own[0].clone())))
    }

    fn landed_by_content(&mut self, tip: &str, trunk: &str) -> usize {
        let Some(base) = self.fork_point(trunk, tip) else { return 0 };
        let flags = ["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", "--ignore-submodules=none", "--end-of-options"];
        let mine = self.changed_paths(&base, tip).unwrap_or_default();
        if mine.is_empty() {
            return 0;
        }
        let theirs_out = self.text_raw(&[&flags[..], &[tip, trunk]].concat());
        if !theirs_out.ok() || theirs_out.out.split('\0').any(|p| !p.is_empty() && mine.contains(p)) {
            return 0;
        }
        mine.len()
    }

    fn blob_at(&mut self, reference: &str, path: &str) -> Option<String> {
        let got = self.text(&["rev-parse", "--verify", "-q", "--end-of-options", &format!("{reference}:{path}")]);
        (got.ok() && !got.out.is_empty()).then(|| got.out.trim().to_owned())
    }

    fn messages(&mut self, trunk: &str, verified_commit: bool) -> Option<String> {
        let trunk_sha = if verified_commit && trunk.len() == 40 && full_sha(trunk) {
            trunk.to_owned()
        } else {
            let resolved = self.text(&["rev-parse", "--verify", "-q", "--end-of-options", &format!("{trunk}^{{commit}}")]);
            if !resolved.ok() || resolved.out.len() != 40 || !full_sha(&resolved.out) {
                return None;
            }
            resolved.out
        };
        if self.messages.as_ref().is_some_and(|m| m.trunk_sha == trunk_sha) {
            return Some(trunk_sha);
        }
        let ground = self.kept.ground_name(&self.common);
        if let Some(ref g) = ground {
            let cached = trunk_messages_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&self.common)
                .filter(|c| c.ground == *g)
                .map(|c| {
                    c.touched = Instant::now();
                    c.messages.clone()
                });
            if let Some(mut prev) = cached {
                if prev.trunk_sha == trunk_sha {
                    self.messages = Some(prev);
                    return Some(trunk_sha);
                }
                let is_anc = self.kept.run_fixed(
                    self.git,
                    &self.common,
                    &self.root,
                    &["merge-base", "--is-ancestor", "--end-of-options", &prev.trunk_sha, &trunk_sha],
                    How { read: true, ..How::default() },
                );
                if is_anc.code == 0 {
                    let range = format!("{}..{trunk_sha}", prev.trunk_sha);
                    let walked = self.kept.run_fixed(
                        self.walk_git,
                        &self.common,
                        &self.root,
                        &["log", "--format=%H%x00%s%x00%B%x1e", "--grep=^land ", "--grep=This reverts commit ", &range],
                        How { read: true, raw: true, ..How::default() },
                    );
                    if !walked.ok() {
                        self.unread = true;
                        return None;
                    }
                    let (delta_lands, delta_reverts) = parse_trunk_messages(&walked.out)?;
                    prepend_index(&mut prev.lands, delta_lands);
                    prepend_index(&mut prev.reverts, delta_reverts);
                    prev.trunk_sha = trunk_sha.clone();
                    store_trunk_messages(&self.common, g.clone(), prev.clone());
                    self.messages = Some(prev);
                    return Some(trunk_sha);
                }
            }
        }
        let (common, git, root) = (&self.common, self.walk_git, self.root.clone());
        let walked = self.kept.run_fixed(git, common, &root, &["log", "--format=%H%x00%s%x00%B%x1e", "--grep=^land ", "--grep=This reverts commit ", &trunk_sha], How { read: true, raw: true, ..How::default() });
        if !walked.ok() {
            self.unread = true;
            return None;
        }
        let (lands, reverts) = parse_trunk_messages(&walked.out)?;
        let built = Messages { trunk_sha: trunk_sha.clone(), lands, reverts };
        if let Some(g) = ground {
            store_trunk_messages(&self.common, g, built.clone());
        }
        self.messages = Some(built);
        Some(trunk_sha)
    }

    fn on_trunk(&mut self, shas: &[String], trunk_sha: &str) -> Vec<Option<bool>> {
        shas.iter().map(|s| match self.text(&["merge-base", "--is-ancestor", s, trunk_sha]).code {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }).collect()
    }

    fn land_commits(&mut self, tip: &str, trunk: &str, trunk_commit: bool) -> Option<Vec<String>> {
        let trunk_sha = self.messages(trunk, trunk_commit)?;
        let cands = self.messages.as_ref()?.lands.get(tip).cloned().unwrap_or_default();
        let on = self.on_trunk(&cands, &trunk_sha);
        Some(cands.into_iter().zip(on).filter(|(_, o)| *o == Some(true)).map(|(c, _)| c).collect())
    }

    fn reverted(&mut self, sha: &str, trunk: &str, trunk_commit: bool) -> Option<bool> {
        let trunk_sha = self.messages(trunk, trunk_commit)?;
        let cands = self.messages.as_ref()?.reverts.get(sha).cloned().unwrap_or_default();
        let on = self.on_trunk(&cands, &trunk_sha);
        if on.iter().any(Option::is_none) {
            return None;
        }
        Some(on.contains(&Some(true)))
    }

    fn landed_by_commit(&mut self, reference: &str, trunk: &str, tip_commit: bool, trunk_commit: bool) -> bool {
        let tip = if tip_commit && reference.len() == 40 && full_sha(reference) {
            reference.to_owned()
        } else {
            let got = self.text(&["rev-parse", "--verify", "-q", "--end-of-options", &format!("{reference}^{{commit}}")]);
            let tip = got.out.trim().to_owned();
            if !got.ok() || tip.len() != 40 || !full_sha(&tip) {
                return false;
            }
            tip
        };
        let Some(base) = self.fork_point(trunk, &tip) else { return false };
        let mine: Vec<String> = self.changed_paths(&base, &tip).unwrap_or_default().into_iter().collect();
        if mine.is_empty() {
            return false;
        }
        for land in self.land_commits(&tip, trunk, trunk_commit).unwrap_or_default() {
            if self.reverted(&land, trunk, trunk_commit) != Some(false) {
                continue;
            }
            let parent = self.text(&["rev-parse", "--verify", "-q", &format!("{land}^")]);
            let parent = parent.out.trim().to_owned();
            if parent.is_empty() {
                continue;
            }
            let mut carried = true;
            for p in &mine {
                let (t, l, pa) = (self.blob_at(&tip, p), self.blob_at(&land, p), self.blob_at(&parent, p));
                if l == t || pa == t || l != pa {
                    continue;
                }
                carried = false;
                break;
            }
            if !carried {
                continue;
            }
            return self.change_undone_off_ledger(&base, trunk, &mine).is_none();
        }
        false
    }

    fn change_undone_off_ledger(&mut self, base: &str, trunk: &str, paths: &[String]) -> Option<String> {
        for p in paths {
            if self.blob_at(base, p) != self.blob_at(trunk, p) {
                continue;
            }
            let subject = self.text(&["log", "-1", "--format=%s", "--full-history", "--end-of-options", trunk, "--", p]);
            let s = subject.out.trim();
            if !subject.ok() || !(s.starts_with("land ") || s.starts_with("Revert ")) {
                return Some(p.clone());
            }
        }
        None
    }

    /// The kind of a kept standing. A judge under other bounds may find a land this one did not look far enough for, so the
    /// bounds are part of it.
    fn standing_kind(&self) -> String {
        format!("standing {:?}", self.caps)
    }

    /// The state a tip was judged to have at an earlier trunk, when nothing the trunk gained since can have turned it
    /// (`crate::trunkgain`) and no land message names the tip. One read per trunk move answers every lane. None: judge it.
    fn still_stands(&mut self, tip: &str, trunk: &str) -> Option<&'static str> {
        let kind = self.standing_kind();
        let (generation, held) = self.kept.facts(&self.common, &kind, &[tip]);
        let mut standing: Standing = serde_json::from_str(&held.into_iter().next().flatten()?).ok()?;
        let state = [NOT_ANCESTOR, UNKNOWN].into_iter().find(|s| *s == standing.verdict)?;
        if standing.at == trunk {
            return Some(state);
        }
        self.messages(trunk, true)?;
        if self.messages.as_ref().is_none_or(|m| m.lands.contains_key(tip)) {
            return None;
        }
        let gained = self.trunk_gained(&standing.at, trunk)?;
        match standing.after(trunk, &gained) {
            Turn::Stands => {}
            Turn::Twins(pairs) => {
                let commits: Vec<String> = pairs.iter().flat_map(|(a, b)| [a.clone(), b.clone()]).collect();
                let ids = self.patch_ids(&commits, "--stable")?;
                if trunkgain::twins(&pairs, &ids) {
                    return None;
                }
            }
            Turn::Judge => return None,
        }
        self.keep_standing(&kind, generation, tip, &standing);
        Some(state)
    }

    fn keep_standing(&mut self, kind: &str, generation: Option<u64>, tip: &str, standing: &Standing) {
        if let Ok(fact) = serde_json::to_string(standing) {
            self.kept.learn(&self.common, kind, generation, vec![(tip.to_owned(), fact)]);
        }
    }

    fn note_standing(&mut self, tip: &str, trunk: &str, state: &str) {
        let kind = self.standing_kind();
        let (generation, _) = self.kept.facts(&self.common, &kind, &[]);
        let Some(base) = self.fork_point(trunk, tip) else { return };
        let Some(mine) = self.changed_paths(&base, tip) else { return };
        let Some(differs) = self.changed_paths(tip, trunk) else { return };
        let own = self.text_raw(&[&trunkgain::COMMITS[..], &[&format!("{trunk}..{tip}")]].concat());
        if !own.ok() || self.unread {
            return;
        }
        if let Some(standing) = Standing::new(trunk, state, trunkgain::commits(&own.out), &mine, &differs) {
            self.keep_standing(&kind, generation, tip, &standing);
        }
    }

    /// What the trunk gained; None when `to` does not descend from `from`.
    fn trunk_gained(&mut self, from: &str, to: &str) -> Option<std::sync::Arc<trunkgain::Gained>> {
        let common = self.common.clone();
        trunkgain::gained(&common, from, to, |words| {
            let got = self.text_raw(words);
            got.ok().then_some(got.out)
        })
    }

    /// The commit each tip's own work starts from, for the tips it is one question away: `merge-base TIP trunk` for all of
    /// them out of one walk. A tip's commits outside the trunk end at a few commits inside it, and the newest of those is
    /// the merge base. Those few stay the same when the trunk moves beside the tip, so which is newest is asked once.
    /// With it come the tip's own commits, those the trunk does not hold: two tips that share none of them meet on the
    /// trunk. Empty when git does not say.
    pub fn stands(&mut self, tips: &BTreeSet<String>, trunk: &str) -> HashMap<String, Stand> {
        let not = format!("^{trunk}");
        let words = ["rev-list", "--parents", "--end-of-options"].into_iter().chain(tips.iter().map(String::as_str)).chain([not.as_str()]);
        let walked = self.text(&words.collect::<Vec<_>>());
        if !walked.ok() {
            return HashMap::new();
        }
        let mut stands = HashMap::new();
        for (tip, edge, own) in edges(&walked.out, tips) {
            let found = if edge.len() > 1 {
                let words: Vec<&str> = ["merge-base", "--independent", "--end-of-options"].into_iter().chain(edge.iter().map(String::as_str)).collect();
                let newest = self.text(&words);
                newest.out.lines().next().filter(|l| newest.ok() && full_sha(l)).map(str::to_owned)
            } else {
                edge.into_iter().next()
            };
            stands.insert(tip, Stand { base: found, own });
        }
        stands
    }

    /// The paths that differ between two commits, a rename as its two; None when git does not say.
    fn changed_paths(&mut self, from: &str, to: &str) -> Option<BTreeSet<String>> {
        let got = self.text_raw(&["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", "--ignore-submodules=none", "--end-of-options", from, to]);
        got.ok().then(|| got.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
    }

    fn landed_by_row(&mut self, rows: &[(String, String)], tip: &str, trunk_sha: &str) -> bool {
        for (row_tip, sha) in rows.iter().rev() {
            if row_tip == tip && sha.len() == 40 && full_sha(sha) && self.ancestry(sha, trunk_sha) == ANCESTOR {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn lane_judged(
        &mut self,
        lane: &str,
        tip: Option<&str>,
        retired: bool,
        trunk_sha: &str,
        trunk_commit: bool,
        tip_commit: bool,
        ahead_hint: Option<u64>,
        rows: &[(String, String)],
        doc: &LandDoc,
        project: Option<&str>,
        first: bool,
        shadow: Option<&Path>,
    ) -> Verdict {
        let Some(tip) = tip else {
            return Verdict { state: LANE_GONE, proof: "no lane branch and no retired tip — there is nothing under this lease to ask the trunk about".into() };
        };
        let record = record_word(doc, tip, project);
        if first {
            match record {
                RecordWord::Unlanded => {
                    return Verdict { state: LANE_UNLANDED, proof: "the landing record names this tip as not landed (taken out of main again, or handed in and not answered yet) — git's rules were not asked".into() };
                }
                RecordWord::Landed => {
                    return Verdict { state: LANE_LANDED, proof: "the landing record holds this tip: landed in, and not taken out — git's rules were not asked".into() };
                }
                RecordWord::Unknown => {
                    return Verdict { state: LANE_UNKNOWN, proof: "the landing record cannot answer this tip (it did not read, or its row is of another project) — nothing is released on git's guess".into() };
                }
                RecordWord::Unmentioned => {}
            }
        }
        let git = self.lane_judged_git(lane, tip, retired, trunk_sha, trunk_commit, tip_commit, ahead_hint, rows);
        if !first {
            if let Some(path) = shadow {
                let differs = match record {
                    RecordWord::Landed => git.state != LANE_LANDED,
                    RecordWord::Unlanded => git.state != LANE_UNLANDED,
                    RecordWord::Unknown => git.state != LANE_UNKNOWN,
                    RecordWord::Unmentioned => false,
                };
                if differs && shadow_said_once(path, lane, tip) {
                    write_shadow_line(path, lane, tip, git.state, record);
                }
            }
        }
        git
    }

    #[allow(clippy::too_many_arguments)]
    fn lane_judged_git(
        &mut self,
        lane: &str,
        tip: &str,
        retired: bool,
        trunk_sha: &str,
        trunk_commit: bool,
        tip_commit: bool,
        ahead_hint: Option<u64>,
        rows: &[(String, String)],
    ) -> Verdict {
        let named = tip_commit && trunk_commit && ahead_hint.is_some_and(|n| n > 0) && !rows.iter().any(|(t, _)| t == tip);
        self.unread = false;
        let carried = if named { self.still_stands(tip, trunk_sha) } else { None };
        let mut state = carried.unwrap_or_else(|| self.landed_state_hinted(tip, trunk_sha, ahead_hint));
        if carried.is_none() && (state == NOT_ANCESTOR || state == UNKNOWN) {
            if self.landed_by_row(rows, tip, trunk_sha) {
                state = LANDED_BY_ROW;
            } else if self.landed_by_commit(tip, trunk_sha, tip_commit, trunk_commit) {
                state = LANDED_BY_COMMIT;
            } else if self.landed_by_content(tip, trunk_sha) > 0 {
                state = LANDED_BY_CONTENT;
            }
            if named && (state == NOT_ANCESTOR || state == UNKNOWN) && !self.unread {
                self.note_standing(tip, trunk_sha, state);
            }
        }
        let mut word = proof_word(state).to_owned();
        if retired {
            word.push_str(" — the branch is retired; this is its preserved tip");
        }
        if [PATCH_EQUIVALENT, LANDED_BY_ROW, LANDED_BY_COMMIT, LANDED_BY_CONTENT].contains(&state) || (state == ANCESTOR && retired) {
            return Verdict { state: LANE_LANDED, proof: word };
        }
        if state == NOT_ANCESTOR {
            return Verdict { state: LANE_UNLANDED, proof: word };
        }
        if state != ANCESTOR {
            return Verdict { state: LANE_UNKNOWN, proof: word };
        }
        let branch = format!("lane/{lane}");
        let (carried, dropped) = self.authored_at(&branch, tip).unwrap_or((None, None));
        if carried == Some(true) {
            return Verdict { state: LANE_LANDED, proof: word };
        }
        if carried == Some(false) {
            return Verdict { state: LANE_UNSTARTED, proof: "the tip is on the trunk and this branch holds no commit of its own (claimed and not started, or landed under another name)".into() };
        }
        if let Some(dropped) = dropped {
            let state = self.landed_state(&dropped, trunk_sha);
            let short: String = dropped.chars().take(12).collect();
            let place = format!("{short}, which {branch} no longer carries");
            if RETIRABLE.contains(&state) {
                return Verdict { state: LANE_LANDED, proof: format!("{} — judged by its last authored commit {place}", proof_word(state)) };
            }
            if state == NOT_ANCESTOR {
                return Verdict { state: LANE_UNLANDED, proof: format!("the branch sits at the trunk, but the lane wrote {place}, and that work is on neither the branch nor the trunk — only in the reflog, which a release deletes") };
            }
            return Verdict { state: LANE_UNKNOWN, proof: format!("the branch sits at the trunk, but the lane wrote {place}, and {}", proof_word(state)) };
        }
        Verdict { state: LANE_UNKNOWN, proof: "the tip is on the trunk, but the lane's reflog cannot say whether it authored anything, so landed and never-started cannot be told apart".into() }
    }

    pub fn lanes_landed(&mut self, lanes: &BTreeSet<String>, doc: &LandDoc, project: Option<&str>, first: bool, shadow: Option<&Path>) -> BTreeMap<String, Verdict> {
        if lanes.is_empty() {
            return BTreeMap::new();
        }
        let mut at = self.landing(lanes, doc, project, first, shadow);
        lanes.iter().map(|lane| (lane.clone(), self.lane_landed(&mut at, lane))).collect()
    }

    /// What every one of `lanes` is judged from, read once for them all: the trunk, each lane's tip and the landing record.
    /// The board judges a lane at a time, letting other readers in between, and asks this once before the first.
    pub fn landing(&mut self, lanes: &BTreeSet<String>, doc: &LandDoc, project: Option<&str>, first: bool, shadow: Option<&Path>) -> Landing {
        self.landing_read(lanes, doc, project, first, shadow).unwrap_or_else(|why| Landing { why: Some(why), ..Landing::default() })
    }

    fn landing_read(&mut self, lanes: &BTreeSet<String>, doc: &LandDoc, project: Option<&str>, first: bool, shadow: Option<&Path>) -> Result<Landing, String> {
        if !self.root.join(".git").exists() {
            return Err(format!("no git checkout at {}", self.root.display()));
        }
        let (trunk, blind) = self.trunk_read(true)?;
        if let Some((what, next)) = blind {
            return Err(format!("{what} — next: {next}"));
        }
        let full = trunk_ref_full(&trunk).unwrap_or_else(|| trunk.clone());
        let trunk_commit_sha = {
            let got = self.text(&["rev-parse", "--verify", "-q", &format!("{full}^{{commit}}")]);
            (got.ok() && got.out.len() == 40 && full_sha(&got.out)).then_some(got.out)
        };
        let mut ref_patterns: Vec<String> = vec![full.clone()];
        ref_patterns.extend(lanes.iter().map(|l| format!("refs/heads/lane/{l}")));
        for prefix in RETIRED {
            ref_patterns.extend(lanes.iter().map(|l| format!("{prefix}lane/{l}")));
        }
        let mut refs: HashMap<String, RefInfo> = HashMap::new();
        let mut batched = false;
        if let Some(ref base_sha) = trunk_commit_sha {
            let fmt = format!("--format=%(objectname)%09%(objecttype)%09%(refname)%09%(ahead-behind:{base_sha})");
            let mut arg_refs: Vec<&str> = vec!["for-each-ref", &fmt];
            arg_refs.extend(ref_patterns.iter().map(String::as_str));
            let listed = self.text(&arg_refs);
            if listed.ok() {
                batched = true;
                for line in listed.out.lines() {
                    let fields: Vec<&str> = line.split('\t').collect();
                    if fields.len() == 4 && !fields[2].is_empty() {
                        let is_commit = fields[1] == "commit";
                        let ahead = is_commit
                            .then(|| {
                                let (a, b) = fields[3].split_once(' ')?;
                                (!a.is_empty() && !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit())).then(|| a.parse::<u64>().ok()).flatten()
                            })
                            .flatten();
                        refs.insert(fields[2].to_owned(), RefInfo { sha: fields[0].to_owned(), is_commit, ahead });
                    }
                }
            }
        }
        if !batched {
            let mut arg_refs: Vec<&str> = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
            arg_refs.extend(ref_patterns.iter().map(String::as_str));
            let listed = self.text(&arg_refs);
            if !listed.ok() {
                return Err(format!("the refs could not be read (git for-each-ref rc {})", listed.code));
            }
            for line in listed.out.lines() {
                if let Some((s, n)) = line.split_once(' ') {
                    if !n.is_empty() {
                        refs.insert(n.to_owned(), RefInfo { sha: s.to_owned(), is_commit: false, ahead: None });
                    }
                }
            }
        }
        let trunk_info = refs.get(&full).ok_or_else(|| format!("the trunk {trunk} does not resolve here"))?;
        let trunk_sha = trunk_info.sha.clone();
        let trunk_is_commit = trunk_info.is_commit && trunk_commit_sha.as_deref() == Some(trunk_sha.as_str());
        let rows: Vec<(String, String)> = Vec::new();
        Ok(Landing { why: None, trunk_sha, trunk_is_commit, refs, rows, doc: std::sync::Arc::new(doc.clone()), project: project.map(str::to_owned), first, shadow: shadow.map(Path::to_path_buf), messages: None })
    }

    /// One lane's verdict from what `landing` read for it, sharing what the lanes before it learned of the trunk.
    pub fn lane_landed(&mut self, at: &mut Landing, lane: &str) -> Verdict {
        if let Some(why) = &at.why {
            return Verdict { state: LANE_UNKNOWN, proof: why.clone() };
        }
        let branch = format!("lane/{lane}");
        let tip_info = at.refs.get(&format!("refs/heads/{branch}"));
        let retired_info = if tip_info.is_some() {
            None
        } else {
            at.refs.get(&format!("{}{branch}", RETIRED[0])).or_else(|| at.refs.get(&format!("{}{branch}", RETIRED[1])))
        };
        let chosen = tip_info.or(retired_info);
        let tip = chosen.map(|i| i.sha.as_str());
        let tip_commit = chosen.is_some_and(|i| i.is_commit);
        let ahead_hint = if at.trunk_is_commit && tip_commit { chosen.and_then(|i| i.ahead) } else { None };
        std::mem::swap(&mut self.messages, &mut at.messages);
        let verdict = self.lane_judged(lane, tip, retired_info.is_some(), &at.trunk_sha, at.trunk_is_commit, tip_commit, ahead_hint, &at.rows, &at.doc, at.project.as_deref(), at.first, at.shadow.as_deref());
        std::mem::swap(&mut self.messages, &mut at.messages);
        verdict
    }
}

struct RefInfo {
    sha: String,
    is_commit: bool,
    ahead: Option<u64>,
}

#[derive(Default)]
pub struct Landing {
    why: Option<String>,
    trunk_sha: String,
    trunk_is_commit: bool,
    refs: HashMap<String, RefInfo>,
    rows: Vec<(String, String)>,
    doc: std::sync::Arc<LandDoc>,
    project: Option<String>,
    first: bool,
    shadow: Option<PathBuf>,
    messages: Option<Messages>,
}

/// Where a tip stands: the commit its own work starts from, and the commits that are its own ([`Repo::stands`]).
#[derive(Default)]
pub struct Stand {
    pub base: Option<String>,
    pub own: std::collections::HashSet<String>,
}

/// Out of `rev-list --parents TIPS ^trunk`, the trunk commits each tip's own commits stand on (a tip with none is itself
/// one), and its own commits.
fn edges(walked: &str, tips: &BTreeSet<String>) -> Vec<(String, BTreeSet<String>, std::collections::HashSet<String>)> {
    let parents: HashMap<&str, Vec<&str>> = walked
        .lines()
        .filter_map(|l| {
            let mut words = l.split(' ');
            Some((words.next()?, words.collect()))
        })
        .collect();
    tips.iter()
        .map(|tip| {
            let (mut edge, mut own) = (BTreeSet::new(), std::collections::HashSet::new());
            let (mut seen, mut next) = (std::collections::HashSet::new(), vec![tip.as_str()]);
            while let Some(at) = next.pop() {
                match parents.get(at) {
                    None => {
                        edge.insert(at.to_owned());
                    }
                    Some(up) => {
                        own.insert(at.to_owned());
                        next.extend(up.iter().copied().filter(|p| seen.insert(*p)));
                    }
                }
            }
            (tip.clone(), edge, own)
        })
        .collect()
}

/// The repository's watched part, walked once per board and only when a read misses.
fn repo_deps(cache: &mut Option<Vec<Dep>>, common: &Path, limit: usize) -> Vec<Dep> {
    cache.get_or_insert_with(|| crate::kept::repo_deps(common, limit).unwrap_or_default()).clone()
}

/// Whether `tok` is a pure commit-SHA revision token (no symbolic/ref names): `<40hex>`, `^<40hex>`, or `<40hex>..<40hex>`.
fn is_sha_rev_token(tok: &str) -> bool {
    if full_sha(tok) {
        return true;
    }
    if let Some(rest) = tok.strip_prefix('^') {
        return full_sha(rest);
    }
    if let Some((a, b)) = tok.split_once("..") {
        return full_sha(a) && full_sha(b);
    }
    false
}

/// Whether `args` is a pure commit-SHA immutable query whose answer cannot be altered by ref/branch/worktree moves.
fn is_immutable_sha_query(args: &[&str]) -> bool {
    // Strip leading `-c key=val` pairs (e.g. `patch_ids`'s `-c diff.noprefix=false log ...`).
    let mut rest = args;
    while rest.len() >= 2 && rest[0] == "-c" {
        rest = &rest[2..];
    }
    let Some((&cmd, tail)) = rest.split_first() else {
        return false;
    };
    match cmd {
        "cat-file" => matches!(
            tail,
            ["-e", spec]
                if full_sha(spec)
                    || spec.strip_suffix("^{commit}").is_some_and(full_sha)
                    || spec.strip_suffix("^{tree}").is_some_and(full_sha)
                    || spec.strip_suffix("^{blob}").is_some_and(full_sha)
        ),
        "rev-parse" => {
            let mut revs = tail.iter().copied().filter(|a| !a.starts_with('-'));
            let Some(spec) = revs.next() else { return false };
            revs.next().is_none()
                && (spec.strip_suffix("^{commit}").is_some_and(full_sha)
                    || spec.strip_suffix("^{tree}").is_some_and(full_sha)
                    || spec.split_once(':').is_some_and(|(h, p)| full_sha(h) && !p.is_empty()))
        }
        "merge-base" | "diff" | "cherry" | "rev-list" | "log" | "diff-tree" | "merge-tree" => {
            let mut saw_rev = false;
            let mut after_eoo = false;
            for &a in tail {
                if a == "--" {
                    break;
                }
                if a == "--end-of-options" {
                    after_eoo = true;
                    continue;
                }
                if !after_eoo && a.starts_with('-') {
                    continue;
                }
                if !is_sha_rev_token(a) {
                    return false;
                }
                saw_rev = true;
            }
            saw_rev
        }
        _ => false,
    }
}

/// Pick the narrowest exact dependency set for a repository git read, falling back to `repo_deps`.
fn scoped_repo_deps(cache: &mut Option<Vec<Dep>>, common: &Path, cwd: &Path, args: &[&str], limit: usize) -> Vec<Dep> {
    match args {
        ["config", "--file", file, ..] => {
            let p = Path::new(file);
            if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
                if !parent.as_os_str().is_empty() {
                    return vec![Dep::Entry(parent.to_path_buf(), name.to_os_string())];
                }
            }
        }
        ["config", "--local", ..] | ["remote"] => {
            let gitdir = gitdir_of(cwd);
            return crate::kept::config_deps(common, gitdir.as_deref());
        }
        ["for-each-ref", ..]
        | ["show-ref", ..] => {
            return crate::kept::refs_deps(common, limit).unwrap_or_default();
        }
        ["rev-parse", "--verify", "-q", r]
        | ["rev-parse", "--abbrev-ref", "--symbolic-full-name", r]
        | ["symbolic-ref", "-q", r]
            if r.starts_with("refs/") =>
        {
            return crate::kept::refs_deps(common, limit).unwrap_or_default();
        }
        ["reflog", "show", ..] => {
            let before_dd = args.iter().position(|&a| a == "--").unwrap_or(args.len());
            if let Some(&branch) = args[2..before_dd].last().filter(|a| !a.starts_with('-')) {
                let deps = crate::kept::reflog_deps(common, branch);
                if !deps.is_empty() {
                    return deps;
                }
            }
        }
        _ => {}
    }
    repo_deps(cache, common, limit)
}

enum Accounting {
    Unknown,
    Unmatched,
    Accounted { matched: bool, empty: bool },
}

fn land_subject(subject: &str) -> Option<String> {
    let rest = subject.strip_prefix("land ")?;
    let (lane, rest) = rest.split_once(": tip ")?;
    if lane.is_empty() || lane.contains(char::is_whitespace) {
        return None;
    }
    let tip: String = rest.chars().take(40).collect();
    let after = rest.get(40..)?.strip_prefix(" composed onto trunk ")?;
    let trunk: String = after.chars().take_while(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()).collect();
    let boundary = after[trunk.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
    (tip.len() == 40 && full_sha(&tip) && !trunk.is_empty() && boundary).then_some(tip)
}

fn proof_word(state: &str) -> &'static str {
    match state {
        ANCESTOR => "LANDED by ancestry (the tip itself is on the trunk)",
        PATCH_EQUIVALENT => "LANDED by patch identity (every commit is on the trunk under a rebased sha; ancestry alone says no)",
        NOT_ANCESTOR => "NOT landed by ancestry or patch identity",
        UNSTARTED => "UNSTARTED (the branch sits at the trunk and no commit of its own is proven — an empty branch is not a landed one)",
        LANDED_BY_ROW => "LANDED by its fast land row (that row names this exact tip and the trunk holds the sha it landed as; ancestry and patch identity cannot see a composed land)",
        LANDED_BY_COMMIT => "LANDED by its land commit on the trunk (the composed land names this exact tip; the land row ledger is per-host, so a land run on another node has no row here)",
        LANDED_BY_CONTENT => "LANDED by content (every path the lane changed reads the same on the trunk — a squash merge; ancestry, patch identity and fab's land rows cannot see one)",
        LANDED_EQUIVALENT => "LANDED-EQUIVALENT (every commit is on the trunk under another sha: its own patch-id, a train merge of this lane or its -rN reroll that carried it, or a merge that adds nothing; ancestry and whole-branch patch identity say no)",
        _ => "landedness UNKNOWN (unreadable object, a commit `git cherry` cannot speak for, or a range past the cap)",
    }
}

fn first_line(text: &str) -> String {
    text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_owned()
}

pub use fleetd_infra::shell::quote as shlex_quote;

/// Python's shlex.join.
pub fn shlex_join(words: &[&str]) -> String {
    words.iter().map(|w| shlex_quote(w)).collect::<Vec<_>>().join(" ")
}

/// A checkout's gitdir from its `.git` (a directory, or a file naming one), with no git process.
pub fn gitdir_of(top: &Path) -> Option<PathBuf> {
    let dot = top.join(".git");
    let meta = std::fs::symlink_metadata(&dot).ok()?;
    if meta.is_dir() {
        return std::fs::canonicalize(&dot).ok();
    }
    if !meta.is_file() {
        return None;
    }
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&dot, 64 * 1024, false).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let named = text.lines().next()?.strip_prefix("gitdir: ")?.trim();
    std::fs::canonicalize(top.join(named)).ok()
}

pub fn common_of(top: &Path) -> Option<(PathBuf, PathBuf)> {
    let gitdir = gitdir_of(top)?;
    match fleetd_infra::fs::read_no_follow(&gitdir.join("commondir"), 64 * 1024, false) {
        Ok((bytes, _)) => {
            let rel = String::from_utf8(bytes).ok()?;
            let common = std::fs::canonicalize(gitdir.join(rel.trim())).ok()?;
            Some((gitdir, common))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some((gitdir.clone(), gitdir)),
        Err(_) => None,
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn vcs_ahead_behind_rejects_git_option_injection() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-vcs-w2-inj-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(&dir).env("GIT_CONFIG_GLOBAL", "/dev/null").status().is_ok_and(|s| s.success()));
        assert!(Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--allow-empty", "-q", "-m", "init"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .is_ok_and(|s| s.success()));
        let mut kept = Kept::new(crate::kept::Bounds {
            buffer: 0,
            watch_max: 0,
            kept_for: Duration::ZERO,
            kept_bytes: 0,
            file_bytes: 0,
        });
        let git = Git { timeout: Duration::from_secs(10) };
        let walk = Git { timeout: Duration::from_secs(10) };
        let common = dir.join(".git");
        let mut repo = Repo::new(&mut kept, &git, &walk, dir.clone(), common, Caps { sequence: 0, twin_window: 0, cherry: 0 }, 0);
        let got = repo.ahead_behind("--branches=nonexistent", "HEAD", None);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, None, "ahead_behind must not parse leading-dash base as a git option");
    }

    #[test]
    fn vcs_gitdir_of_rejects_fifo_without_hanging() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("g5-vcs-w2-fifo-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join(".git");
        let ok = Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success());
        assert!(ok, "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let dir_bg = dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(gitdir_of(&dir_bg));
        });
        let got = rx.recv_timeout(Duration::from_secs(1));
        if got.is_err() {
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
        let res = got.expect("gitdir_of must not hang on a FIFO .git");
        assert_eq!(res, None);
    }

    struct Board {
        top: PathBuf,
        dir: PathBuf,
        lanes: BTreeSet<String>,
    }

    impl Board {
        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "gc.auto=0", "-C"])
                .arg(&self.dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        /// Eight blocks of one file, the first `done` of them rewritten: each rewrite is a diff of about 240 KB.
        fn big(&self, done: usize) {
            let mut text = String::from("head\n");
            text.extend((0..40).map(|i| format!("fixed {i}\n")));
            for block in 0..8 {
                let version = usize::from(block < done);
                text.extend((0..2000).map(|i| format!("block {block} line {i} version {version} {:x<30}\n", "")));
            }
            std::fs::write(self.dir.join("big.txt"), text).unwrap();
        }

        fn new(tag: &str, count: usize) -> Board {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let top = std::env::temp_dir().join(format!("g5-vcs-board-{tag}-{}-{nanos}", std::process::id()));
            let dir = top.join("repo");
            std::fs::create_dir_all(&dir).unwrap();
            let board = Board { top, dir, lanes: (0..count).map(|i| format!("l{i}")).collect() };
            board.git(&["init", "-q", "-b", "main"]);
            board.big(0);
            board.git(&["add", "big.txt"]);
            board.git(&["commit", "-q", "-m", "base"]);
            for lane in &board.lanes {
                board.git(&["checkout", "-q", "-b", &format!("lane/{lane}"), "main"]);
                let text = std::fs::read_to_string(board.dir.join("big.txt")).unwrap();
                std::fs::write(board.dir.join("big.txt"), text.replacen("head", &format!("head {lane}"), 1)).unwrap();
                std::fs::write(board.dir.join(format!("{lane}.txt")), lane).unwrap();
                board.git(&["add", "-A"]);
                board.git(&["commit", "-q", "-m", lane]);
            }
            board.git(&["checkout", "-q", "main"]);
            for done in 1..=8 {
                board.big(done);
                board.git(&["commit", "-q", "-am", &format!("block {done}")]);
            }
            for lane in &board.lanes {
                board.git(&["checkout", "-q", &format!("lane/{lane}")]);
                board.git(&["merge", "-q", "--no-edit", "main"]);
            }
            board.git(&["checkout", "-q", "main"]);
            board
        }

        /// One board's verdicts, each lane in a hold of its own as the board walks them, and the git processes it started.
        fn judge(&self, kept: &mut Kept, doc: &LandDoc, project: Option<&str>, first: bool, shadow: Option<&Path>) -> (BTreeMap<String, (&'static str, String)>, u64) {
            let git = Git { timeout: Duration::from_secs(60) };
            let before = kept.started;
            let caps = Caps { sequence: 64, twin_window: 1000, cherry: 1000 };
            let step = |kept: &mut Kept, f: &mut dyn FnMut(&mut Repo)| {
                f(&mut Repo::new(kept, &git, &git, self.dir.clone(), self.dir.join(".git"), caps, 10_000));
            };
            let (mut at, mut said) = (Landing::default(), BTreeMap::new());
            step(kept, &mut |repo| at = repo.landing(&self.lanes, doc, project, first, shadow));
            for lane in &self.lanes {
                step(kept, &mut |repo| {
                    let v = repo.lane_landed(&mut at, lane);
                    said.insert(lane.clone(), (v.state, v.proof));
                });
            }
            (said, kept.started - before)
        }

        fn kept() -> Kept {
            Kept::new(crate::kept::Bounds { buffer: 64 << 10, watch_max: 10_000, kept_for: Duration::from_secs(900), kept_bytes: 1 << 20, file_bytes: 64 << 20 })
        }
    }

    impl Drop for Board {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.top);
        }
    }

    #[test]
    fn a_verdict_reached_past_an_unanswered_question_is_not_kept() {
        let board = Board::new("unread", 2);
        board.git(&["checkout", "-q", "lane/l0"]);
        std::fs::write(board.dir.join("l0.txt"), "a second commit").unwrap();
        board.git(&["commit", "-q", "-am", "l0 again"]);
        board.git(&["checkout", "-q", "main"]);
        // A squash: only the content says it landed, and the one question that would say so gets no answer.
        board.git(&["merge", "-q", "--squash", "lane/l0"]);
        board.git(&["commit", "-q", "-m", "squash"]);
        let trunk = board.git(&["rev-parse", "main"]);
        let shim = board.top.join("git");
        let body = format!("#!/bin/sh\ncase \"$*\" in *'diff --name-only'*{trunk}) exit 3;; esac\nexec git \"$@\"\n");
        fleetd_infra::fs::replace_unsynced(&shim, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).unwrap();
        let mut kept = Board::kept();
        let (blind, _) = crate::git::with_bin(Some(&shim), || board.judge(&mut kept, &LandDoc::default(), None, false, None));
        assert_eq!(blind["l0"].0, LANE_UNLANDED, "the shim hid the land: {blind:?}");
        let (said, _) = board.judge(&mut kept, &LandDoc::default(), None, false, None);
        assert_eq!((said["l0"].0, said["l1"].0), (LANE_LANDED, LANE_UNLANDED), "{said:?}");
    }

    #[test]
    fn the_land_record_answers_a_tip_before_the_git_rules() {
        let board = Board::new("record", 2);
        let trunk = board.git(&["rev-parse", "main"]);
        let tip0 = board.git(&["rev-parse", "lane/l0"]);
        let row = serde_json::json!({"project": "toy", "lane": "lane/l0", "seat": "t", "commit": trunk, "at": "1970-01-01T00:00:00Z"});
        let mut kept = Board::kept();
        // Landed: the record holds the tip, and git's ancestry agrees (main merged the lane).
        let mut doc = LandDoc::default();
        doc.rows.insert(tip0.clone(), row.clone());
        let (said, _) = board.judge(&mut kept, &doc, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_LANDED, "the record holds l0's tip: {said:?}");
        assert_eq!(said["l1"].0, LANE_UNLANDED, "the record does not name l1's tip, so git's rules still judge it: {said:?}");
        // Taken out while the tip is still an ancestor of main: the record says not landed, git's ancestry would say landed.
        doc.out.insert(tip0.clone());
        let (said, _) = board.judge(&mut kept, &doc, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_UNLANDED, "landed and then taken out reads not landed even while the tip is an ancestor: {said:?}");
        // The same tip entered again: out cleared, the row stands — landed.
        doc.out.remove(&tip0);
        let (said, _) = board.judge(&mut kept, &doc, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_LANDED, "the same tip entered again reads landed: {said:?}");
        // Handed in and not answered yet (waits): not landed, whichever project it waits in.
        let mut waits = LandDoc::default();
        waits.waits.insert(tip0.clone());
        let (said, _) = board.judge(&mut kept, &waits, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_UNLANDED, "a tip handed in with no answer reads not landed: {said:?}");
        // An unreadable record answers nothing: UNKNOWN, never git's guess.
        let mut unreadable = LandDoc::unreadable();
        unreadable.rows.insert(tip0.clone(), row.clone());
        let (said, _) = board.judge(&mut kept, &unreadable, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_UNKNOWN, "an unreadable record reads UNKNOWN, never git's guess: {said:?}");
        // A row of another project does not answer this checkout: UNKNOWN (project A took T out, B landed the same T).
        let mut other = LandDoc::default();
        other.rows.insert(tip0.clone(), serde_json::json!({"project": "other", "lane": "lane/l0", "seat": "t", "commit": trunk, "at": "1970-01-01T00:00:00Z"}));
        let (said, _) = board.judge(&mut kept, &other, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_UNKNOWN, "a row of another project reads UNKNOWN: {said:?}");
        // The same tip taken out by A and landed by B, asked for A: the row names B, so A gets UNKNOWN, not git's.
        let mut taken = LandDoc::default();
        taken.rows.insert(tip0.clone(), serde_json::json!({"project": "other", "lane": "lane/l0", "seat": "t", "commit": trunk, "at": "1970-01-01T00:00:00Z"}));
        taken.out.insert(tip0.clone());
        let (said, _) = board.judge(&mut kept, &taken, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_UNKNOWN, "a tip taken out by A and landed by B reads UNKNOWN for A: {said:?}");
        // A tip A took out with no row at all still reads not landed (out answers whatever project holds it).
        let mut bare = LandDoc::default();
        bare.out.insert(tip0.clone());
        let (said, _) = board.judge(&mut kept, &bare, Some("toy"), true, None);
        assert_eq!(said["l0"].0, LANE_UNLANDED, "a tip out with no row reads not landed: {said:?}");
        // A row that names a project, and no project known here to compare with: the row may be another project's, so
        // it answers nothing — UNKNOWN, never git's guess (the same counterexample through the door of a missing project).
        let mut blind = LandDoc::default();
        blind.rows.insert(tip0.clone(), row.clone());
        let (said, _) = board.judge(&mut kept, &blind, None, true, None);
        assert_eq!(said["l0"].0, LANE_UNKNOWN, "a row of a project, with no project known here, reads UNKNOWN: {said:?}");
        // Shadow: git's answer decides, and one line where the two answers differ — l0, whose tip is ahead of main so
        // git's ancestry says unlanded while the record holds it (landed); l1 gets no line, the record does not name
        // its tip and so the two answers are no difference.
        let shadow = board.top.join("land-record-shadow.jsonl");
        let mut shadowed = LandDoc::default();
        shadowed.rows.insert(tip0.clone(), row.clone());
        let (said, _) = board.judge(&mut kept, &shadowed, Some("toy"), false, Some(&shadow));
        assert_eq!(said["l0"].0, LANE_UNLANDED, "shadow still lets git decide, and the lane's tip is ahead of main: {said:?}");
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&shadow).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(lines.len(), 1, "one line, where the two answers differ: {lines:?}");
        assert!(lines.iter().all(|l| l.get("lane").is_some() && l.get("tip").is_some() && l.get("git").is_some() && l.get("record").is_some()), "{lines:?}");
        assert_eq!(lines[0].get("record").and_then(serde_json::Value::as_str), Some("landed"), "the line names the record's word beside git's: {lines:?}");
        // A second reading of the same board writes none: the lane and tip already have their line.
        let (said, _) = board.judge(&mut kept, &shadowed, Some("toy"), false, Some(&shadow));
        assert_eq!(said["l0"].0, LANE_UNLANDED, "shadow still lets git decide: {said:?}");
        let again: Vec<serde_json::Value> = std::fs::read_to_string(&shadow).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(again.len(), 1, "a second reading of the same lane and tip writes no line: {again:?}");
    }

    /// danger: false-green: measures thread-self rchar around render_patch_ids over 8x~240KB diffs so reading git log -p into fleetd fails.
    #[test]
    #[cfg(target_os = "linux")]
    fn render_patch_ids_streams_diff_directly_into_patch_id_without_reading_it_into_fleetd() {
        let board = Board::new("patch-pipe", 1);
        let shas: Vec<String> = board.git(&["rev-list", "--max-count=8", "main"]).lines().map(str::to_owned).collect();
        let refs: Vec<&str> = shas.iter().map(String::as_str).collect();
        let mut kept = Board::kept();
        let git = Git { timeout: Duration::from_secs(60) };
        let caps = Caps { sequence: 64, twin_window: 1000, cherry: 1000 };
        let mut repo = Repo::new(&mut kept, &git, &git, board.dir.clone(), board.dir.join(".git"), caps, 10_000);
        let rchar = || {
            std::fs::read_to_string("/proc/thread-self/io")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .unwrap()
        };
        let before = rchar();
        let ids = repo.render_patch_ids(&refs, "--stable").expect("render_patch_ids");
        let delta = rchar().saturating_sub(before);
        assert_eq!(ids.len(), 8, "all 8 non-empty commits must get patch-ids: {ids:?}");
        assert!(ids.values().all(|id| full_sha(id)), "every patch-id must be a 40-hex hash: {ids:?}");
        assert!(delta < 256 * 1024, "render_patch_ids read {delta} B into fleetd thread rchar (expected < 256 KiB kernel-piped)");
    }

    /// danger: stuck: advancing trunk by one commit must walk only prev..new instead of re-reading the entire trunk land history.
    #[test]
    #[cfg(target_os = "linux")]
    fn trunk_messages_walks_incrementally_after_trunk_advance() {
        let board = Board::new("trunk-inc", 1);
        let pad = "body-line-padding-for-realistic-land-commit-message ".repeat(24);
        let mut first_tip = String::new();
        for i in 0..80u32 {
            let tip = format!("{i:040x}");
            if i == 0 {
                first_tip = tip.clone();
            }
            std::fs::write(board.dir.join("hist.txt"), format!("step {i}\n")).unwrap();
            board.git(&["add", "hist.txt"]);
            board.git(&["commit", "-q", "-m", &format!("land lane/item-{i}: tip {tip} composed onto trunk deadbeef\n\n{pad}")]);
        }
        let trunk1 = board.git(&["rev-parse", "main"]);
        let git = Git { timeout: Duration::from_secs(60) };
        let caps = Caps { sequence: 64, twin_window: 1000, cherry: 1000 };
        {
            let mut kept = Board::kept();
            let mut repo = Repo::new(&mut kept, &git, &git, board.dir.clone(), board.dir.join(".git"), caps, 10_000);
            let got = repo.land_commits(&first_tip, &trunk1, true).expect("warm land_commits");
            assert_eq!(got.len(), 1);
        }

        // Advance trunk by 1 commit and query from a fresh Repo (simulating a subsequent work.release call).
        let new_tip = "f".repeat(40);
        std::fs::write(board.dir.join("hist.txt"), "step final\n").unwrap();
        board.git(&["add", "hist.txt"]);
        board.git(&["commit", "-q", "-m", &format!("land lane/item-final: tip {new_tip} composed onto trunk deadbeef\n\n{pad}")]);
        let trunk2 = board.git(&["rev-parse", "main"]);

        let rchar = || {
            std::fs::read_to_string("/proc/thread-self/io")
                .unwrap()
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .unwrap()
        };
        let mut kept2 = Board::kept();
        let mut repo2 = Repo::new(&mut kept2, &git, &git, board.dir.clone(), board.dir.join(".git"), caps, 10_000);
        let r0 = rchar();
        let got_new = repo2.land_commits(&new_tip, &trunk2, true).expect("new tip land_commits");
        let got_old = repo2.land_commits(&first_tip, &trunk2, true).expect("old tip land_commits");
        let delta = rchar().saturating_sub(r0);
        assert_eq!(got_new.len(), 1, "new land commit must be indexed");
        assert_eq!(got_old.len(), 1, "historical land commit must stay indexed after incremental advance");
        assert!(
            delta < 20_000,
            "incremental trunk advance read {delta} B (expected < 20 KiB instead of ~100 KiB full trunk walk)"
        );
    }
}
