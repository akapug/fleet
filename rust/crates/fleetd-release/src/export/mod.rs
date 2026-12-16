//! Certified clean-history export (`scripts/export.py` native Rust port) and `export follow`
//! (`fabd/exportfollow.py` native Rust port).
//!
//! Writes one parentless commit per export into a local bare git repo — never touches any
//! remote URL and never carries development history. Every scrub and manifest check runs
//! before any object or ref is written.

pub(crate) mod blobcache;
pub mod approve;
pub(crate) mod checks;
pub mod follow;
pub mod graph;
pub mod land;
pub(crate) mod picture;
pub(crate) mod review;
pub mod scrub;
pub(crate) mod verdictdisk;
pub use verdictdisk::{checked_image, inherit_checked_image};

use crate::ReleaseError;
use fleetd_infra::child::{self, Bounded, QUIET_GIT};
use scrub::{ScrubClass, ScrubFinding, TreeEntry};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

pub const MANIFEST_PATH: &str = "export/manifest.json";
pub const PUBLIC_CARD_PATH: &str = "WHAT-GOES-PUBLIC.md";
pub const CHECKER_PATH: &str = "staging/naive_review.py";
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const NO_REPO_PROGRAMS: &[&str] = &["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgSign=false", "-c", "tag.gpgSign=false"];
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportMode { Check, Apply }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestAuthor { pub name: String, pub email: String }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestRule { pub path: String, pub why: String }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaceEdit {
    pub find: String,
    pub replace: String,
    #[serde(default)] pub count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaceRule {
    pub path: String,
    pub from: String,
    pub why: String,
    #[serde(default)] pub edits: Vec<ReplaceEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EstateAllowed { pub name: String, pub why: String }

fn is_lower_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Source-only review request. Lines are one-based; byte ranges are zero-based and half-open.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedNameSpan {
    path: String, sha256: String, mode: String, line: usize, start: usize, end: usize, why: String,
}

impl ReviewedNameSpan {
    fn valid(&self) -> bool {
        self.mode == "100644" && is_lower_sha256(&self.sha256)
            && !self.path.trim().is_empty() && !self.why.trim().is_empty()
            && self.line > 0 && self.start < self.end
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefAdmitRule { pub path: String, pub refs: Vec<String>, pub why: String }

/// Gen3 `gated_omissions`: a module the export leaves out that shipped code may still import, provided the import sits
/// behind a setting whose shipped value is `expected` (always false) and the graph proves the gate cuts it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatedOmission { pub path: String, pub key: String, pub expected: bool, pub why: String }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRefs {
    pub kinds: Vec<String>,
    pub older_roots: Vec<String>,
    pub history: String,
    pub history_header: String,
    #[serde(default)] pub archives: Vec<String>,
    #[serde(default)] pub admit: Vec<RefAdmitRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportManifest {
    pub author: ManifestAuthor,
    pub max_file_bytes: usize,
    pub include: Vec<ManifestRule>,
    pub exclude: Vec<ManifestRule>,
    #[serde(default)] pub replace: Vec<ReplaceRule>,
    #[serde(default)] pub tailnet_fixture_addresses: Option<Vec<String>>,
    #[serde(default)] pub hostname_fixtures: Vec<String>,
    #[serde(default)] pub estate_names_allowed: Vec<EstateAllowed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub reviewed_name_spans: Vec<ReviewedNameSpan>,
    #[serde(default)] pub refs: Option<ExportRefs>,
    #[serde(default)] pub gated_omissions: Vec<GatedOmission>,
}

impl ExportManifest {
    pub fn parse(raw: &str) -> Result<Self, ReleaseError> {
        let m: Self = serde_json::from_str(raw).map_err(|e| ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: {e}")))?;
        if m.author.name.trim().is_empty() || m.author.email.trim().is_empty() {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: author.name and author.email must be non-empty")));
        }
        if m.max_file_bytes == 0 {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: max_file_bytes must be positive")));
        }
        if m.include.iter().chain(&m.exclude).any(|r| r.path.trim().is_empty() || r.why.trim().is_empty()) {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: include/exclude rules require non-empty path and why")));
        }
        if m.replace.iter().any(|r| r.path.trim().is_empty() || r.from.trim().is_empty() || r.why.trim().is_empty()) {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: replace rules require non-empty path, from, and why")));
        }
        if !m.reviewed_name_spans.iter().all(ReviewedNameSpan::valid) {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: reviewed_name_spans require path, why, mode 100644, lowercase SHA-256, positive line and start < end")));
        }
        if m.replace.iter().flat_map(|r| &r.edits).any(|e| e.find.is_empty() || e.count == Some(0)) {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: replace edits require a non-empty find and positive count")));
        }
        // Every edit names its count, on a cross-path rule as much as a same-path one: an uncounted edit rewrites
        // every occurrence it finds, so one new duplicate in the source silently changes the export with no refusal.
        // A count that no longer matches refuses at substitution time (export::substitute), which is the fail-closed
        // side. A same-path rule additionally needs at least one edit and each edit must change bytes.
        if m.replace.iter().any(|r| r.edits.iter().any(|e| e.count.is_none() || e.find == e.replace)) {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: replace edits require a count and must change bytes")));
        }
        if m.replace.iter().any(|r| r.path == r.from && r.edits.is_empty()) {
            return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: same-path replacements require at least one edit")));
        }
        if m.gated_omissions.iter().any(|r| r.path.is_empty() || r.key.is_empty() || r.expected || r.why.trim().is_empty()) {
            return Err(ReleaseError::ManifestInvalid(format!(r#"{MANIFEST_PATH}: "gated_omissions" must be [{{"path", "key", "expected": false, "why"}}]"#)));
        }
        if let Some(refs) = &m.refs {
            let bad_words = |v: &[String]| v.iter().any(|s| s.is_empty());
            if bad_words(&refs.kinds) || bad_words(&refs.older_roots) || bad_words(&refs.archives)
                || refs.history.trim().is_empty() || refs.history_header.trim().is_empty()
                || refs.admit.iter().any(|r| r.path.is_empty() || r.why.trim().is_empty() || r.refs.is_empty() || bad_words(&r.refs))
            {
                return Err(ReleaseError::ManifestInvalid(format!(
                    "{MANIFEST_PATH}: refs requires non-empty kinds, older_roots, history, history_header, and valid admit rows"
                )));
            }
        }
        Ok(m)
    }

    pub fn tailnet_fixtures(&self) -> BTreeSet<String> {
        match &self.tailnet_fixture_addresses {
            Some(list) => list.iter().map(|s| s.to_ascii_lowercase()).collect(),
            None => scrub::default_tailnet_fixtures(),
        }
    }

    pub fn hostname_fixture_set(&self) -> BTreeSet<String> {
        self.hostname_fixtures.iter().map(|s| s.to_ascii_lowercase()).collect()
    }

    pub fn estate_allowed_set(&self) -> BTreeSet<String> {
        self.estate_names_allowed.iter().map(|e| e.name.trim().to_ascii_lowercase()).collect()
    }
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub repo: PathBuf,
    pub sha: String,
    pub target: Option<String>,
    pub mode: ExportMode,
    pub names_file: PathBuf,
    pub needles_file: PathBuf,
    pub patterns_setting: Option<String>,
    pub pull_label: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResourceLimits {
    pub memory_max_bytes: Option<u64>,
    pub low_priority: bool,
    pub tmp_dir: Option<PathBuf>,
    pub timeout_s: Option<u64>,
    pub verdict_cache_entries: usize,
    /// `Some(dir)` persists per-blob scrub verdicts under `dir` (`<fleet global>/.state/export-verdicts`
    /// in production) so a later process skips rescanning unchanged blobs; `None` keeps them
    /// process-local only. Consulted only under the same fail-closed gate as the memory caches.
    pub verdict_disk_dir: Option<PathBuf>,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            memory_max_bytes: None,
            low_priority: false,
            tmp_dir: None,
            timeout_s: None,
            verdict_cache_entries: blobcache::VERDICT_CACHE_DEFAULT_ENTRIES,
            verdict_disk_dir: None,
        }
    }
}

impl ResourceLimits {
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout_s.map_or(GIT_TIMEOUT, Duration::from_secs)
    }

    pub(crate) fn build_command(&self, program: &str, args: &[&str]) -> Command {
        let mut prefix: Vec<String> = Vec::new();
        // The whole form or no step (gen3 _low_priority): a missing tool fails the step to start, never runs it unbounded.
        if self.low_priority { prefix.extend(["nice", "-n", "19", "ionice", "-c", "3"].map(str::to_owned)); }
        if let Some(bytes) = self.memory_max_bytes.filter(|b| *b > 0) {
            prefix.extend(["prlimit".to_owned(), format!("--as={bytes}"), "--".to_owned()]);
        }
        let mut cmd = if let Some((first, rest)) = prefix.split_first() {
            let mut c = Command::new(first);
            c.args(rest).arg(program);
            c
        } else {
            Command::new(program)
        };
        cmd.args(args);
        if let Some(tmp) = &self.tmp_dir {
            cmd.env("TMPDIR", tmp).env("TMP", tmp).env("TEMP", tmp);
        }
        cmd
    }
}

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str, base: Option<&Path>) -> Result<Self, ReleaseError> {
        use std::os::unix::fs::DirBuilderExt;
        let root = base.map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&root).map_err(|e| ReleaseError::Blocked(format!("create temp root {}: {e}", root.display())))?;
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = fleetd_infra::crypto::random_bytes::<8>()
            .map(|b| fleetd_infra::crypto::hex_encode(&b))
            .unwrap_or_else(|_| format!("{n}"));
        let dir = root.join(format!("{prefix}-{}-{n}-{nonce}", std::process::id()));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| ReleaseError::Blocked(format!("create temp dir {}: {e}", dir.display())))?;
        Ok(Self(dir))
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportOutcome {
    pub ok: bool,
    pub source: String,
    pub commit: Option<String>,
    pub tag: Option<String>,
    pub already_exported: bool,
    pub written: bool,
    pub kept_files: usize,
    pub kept_bytes: usize,
    pub excluded_files: usize,
    pub refusals: Vec<ScrubFinding>,
    pub warnings: Vec<String>,
    pub summary: String,
}

pub(crate) enum ExportRunOutcome {
    Done(ExportOutcome),
    Deferred(String),
}

fn prepare_git_command(repo: &Path, args: &[&str], extra_env: &[(&str, &str)], limits: &ResourceLimits) -> Command {
    let mut full_args: Vec<&str> = Vec::with_capacity(QUIET_GIT.len() + NO_REPO_PROGRAMS.len() + args.len());
    full_args.extend_from_slice(QUIET_GIT);
    full_args.extend_from_slice(NO_REPO_PROGRAMS);
    full_args.extend_from_slice(args);
    let mut cmd = limits.build_command("git", &full_args);
    // Raw objects everywhere: a refs/replace stand-in would show the scrub other bytes than pack-objects copies out.
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_NO_REPLACE_OBJECTS", "1").current_dir(repo);
    // Export and review require local evidence; a partial clone must not lazy-fetch missing objects.
    cmd.env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "");
    // The repo named is the repo used: an inherited GIT_DIR or object directory would send reads and writes elsewhere.
    for k in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"] {
        cmd.env_remove(k);
    }
    for (k, v) in extra_env { cmd.env(k, v); }
    cmd
}

pub(crate) type GitRan = Bounded;

pub(crate) fn git_cmd(repo: &Path, args: &[&str], stdin: Option<&[u8]>, extra_env: &[(&str, &str)]) -> Result<Bounded, ReleaseError> {
    git_cmd_with_limits(repo, args, stdin, extra_env, &ResourceLimits::default())
}

pub(crate) fn git_cmd_with_limits(
    repo: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    extra_env: &[(&str, &str)],
    limits: &ResourceLimits,
) -> Result<Bounded, ReleaseError> {
    let mut cmd = prepare_git_command(repo, args, extra_env, limits);
    let prog = cmd.get_program().to_string_lossy().into_owned();
    child::bounded(&mut cmd, stdin, limits.timeout()).map_err(|e| ReleaseError::Blocked(format!("git {args:?} failed to start ({prog}): {e}")))
}

fn git_stdout_limits(repo: &Path, args: &[&str], limits: &ResourceLimits) -> Result<String, ReleaseError> {
    let ran = git_cmd_with_limits(repo, args, None, &[], limits)?;
    if !ran.ok() {
        return Err(ReleaseError::Blocked(format!("git {args:?} exited {:?}: {}", ran.code(), ran.err_text().trim())));
    }
    Ok(ran.out_text().trim().to_owned())
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, ReleaseError> {
    git_stdout_limits(repo, args, &ResourceLimits::default())
}

/// Validate that `target` is a local bare git repository (never a URL, never the source repo).
pub fn validate_local_bare_target(target: &str, source_repo: &Path) -> Result<PathBuf, ReleaseError> {
    let low = target.trim().to_ascii_lowercase();
    if low.starts_with("http://") || low.starts_with("https://") || low.starts_with("ssh://")
        || low.starts_with("git://") || low.starts_with("git@") || low.contains("://")
    {
        return Err(ReleaseError::Blocked(format!("export target must be a local bare repo path, never a remote URL: {target}")));
    }
    let path = PathBuf::from(target);
    if !path.is_dir() {
        return Err(ReleaseError::Blocked(format!("export target does not exist or is not a directory: {}", path.display())));
    }
    if git_stdout(&path, &["rev-parse", "--is-bare-repository"])? != "true" {
        return Err(ReleaseError::Blocked(format!("export target {} is not a bare git repository", path.display())));
    }
    let tc = git_stdout(&path, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let sc = git_stdout(source_repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let t_real = Path::new(&tc)
        .canonicalize()
        .map_err(|e| ReleaseError::Blocked(format!("cannot canonicalize export target common dir {tc}: {e}")))?;
    let s_real = Path::new(&sc)
        .canonicalize()
        .map_err(|e| ReleaseError::Blocked(format!("cannot canonicalize source repo common dir {sc}: {e}")))?;
    if t_real == s_real {
        return Err(ReleaseError::Blocked("export target cannot be the source repository itself".to_owned()));
    }
    Ok(t_real)
}

pub(crate) fn rule_covers(rule: &str, path: &str) -> bool {
    if rule.ends_with('/') { path.starts_with(rule) } else { path == rule || crate::export_pieces::rule_matches(rule, path) }
}

/// Evaluate manifest rules: most specific (longest pattern) wins; exclude wins ties.
pub fn decide_manifest(
    manifest: &ExportManifest,
    paths: &[String],
    names: &[String],
    needles: &[scrub::NeedleForm],
) -> (BTreeMap<String, (bool, String)>, Vec<ScrubFinding>) {
    let rules: Vec<(&str, bool)> = manifest.include.iter().map(|r| (r.path.as_str(), true))
        .chain(manifest.exclude.iter().map(|r| (r.path.as_str(), false)))
        .collect();
    let (mut decided, mut used, mut problems) = (BTreeMap::new(), BTreeSet::new(), Vec::new());
    for path in paths {
        let mut best: Option<(usize, bool, &str, bool)> = None;
        for &(rule, kept) in &rules {
            if !rule_covers(rule, path) { continue; }
            let cand = (rule.len(), !kept, rule, kept);
            if best.is_none_or(|b| cand > b) { best = Some(cand); }
        }
        match best {
            None => problems.push(ScrubFinding::new(ScrubClass::Undecided, scrub::mask_sensitive(path, names, needles), format!("no rule in {MANIFEST_PATH} includes or excludes it"))),
            Some((_, _, rule, kept)) => { decided.insert(path.clone(), (kept, rule.to_owned())); used.insert((rule, kept)); }
        }
    }
    for &(rule, kept) in &rules {
        if !used.contains(&(rule, kept)) {
            let kind = if kept { "include" } else { "exclude" };
            problems.push(ScrubFinding::new(ScrubClass::StaleRule, scrub::mask_sensitive(rule, names, needles), format!("{kind} rule decides no path")));
        }
    }
    (decided, problems)
}

fn apply_replace_edits(row: &ReplaceRule, body: &[u8], max_file_bytes: usize) -> Result<Vec<u8>, String> {
    // Bound the input and every intermediate before allocating. A manifest raising
    // its own file limit must not turn a small replacement into unbounded expansion.
    let limit = max_file_bytes.min(4 << 20);
    if body.len() > limit { return Err("replace input exceeds the edit size limit".into()); }
    let mut text = String::from_utf8(body.to_vec()).map_err(|_| "replace edits need UTF-8".to_owned())?;
    for (idx, edit) in row.edits.iter().enumerate() {
        // Count and rewrite the same whole names, never a fragment of a filename or identifier.
        // This is narrower than refusal scanning, which must still flag names in compound keys.
        let ident = |c: char| c == '_' || c.is_alphanumeric();
        let spans = text.match_indices(&edit.find).filter(|&(start, hit)| {
            !text[..start].ends_with(ident) && !text[start + hit.len()..].starts_with(ident)
        });
        let matches = spans.clone().count();
        if matches == 0 {
            return Err(format!("replace edit {} matches nothing", idx + 1));
        }
        if let Some(count) = edit.count {
            if matches != count {
                return Err(format!("replace edit {} matches {} times, not {}", idx + 1, matches, count));
            }
        }
        // Non-overlapping matches consume at most text.len() bytes. Divide the
        // remaining budget by the positive match count so expansion cannot overflow.
        let unchanged = text.len() - matches * edit.find.len();
        if edit.replace.len() > (limit - unchanged) / matches {
            return Err(format!("replace edit {} exceeds the edit size limit", idx + 1));
        }
        let mut projected = String::with_capacity(unchanged + matches * edit.replace.len());
        let mut cursor = 0;
        for (start, hit) in spans {
            projected.push_str(&text[cursor..start]);
            projected.push_str(&edit.replace);
            cursor = start + hit.len();
        }
        projected.push_str(&text[cursor..]);
        text = projected;
    }
    if row.path == row.from && text.as_bytes() == body {
        return Err("same-path replacement leaves bytes unchanged".into());
    }
    Ok(text.into_bytes())
}

pub(crate) fn read_git_tree(repo: &Path, commit: &str, limits: &ResourceLimits) -> Result<BTreeMap<String, TreeEntry>, ReleaseError> {
    let ran = git_cmd_with_limits(repo, &["ls-tree", "-r", "-z", commit], None, &[], limits)?;
    if !ran.ok() { return Err(ReleaseError::Blocked(format!("git ls-tree {commit} failed: {}", ran.err_text().trim()))); }
    let mut by_path = BTreeMap::new();
    for rec in ran.out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
        let meta = String::from_utf8_lossy(&rec[..tab]);
        let path = String::from_utf8_lossy(&rec[tab + 1..]).into_owned();
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() == 3 {
            by_path.insert(path, TreeEntry { mode: parts[0].to_owned(), kind: parts[1].to_owned(), oid: parts[2].to_owned() });
        }
    }
    Ok(by_path)
}

/// Stream objects one at a time over ONE persistent `git cat-file --batch` process (O(1) spawns, O(1) blob memory).
pub(crate) fn stream_git_objects<F: FnMut(&str, &str, Vec<u8>)>(repo: &Path, oids: &BTreeSet<String>, limits: &ResourceLimits, mut on_obj: F) -> Result<usize, ReleaseError> {
    if oids.is_empty() { return Ok(0); }
    let timeout = limits.timeout();
    let deadline = fleetd_infra::time::Deadline::after(timeout).ok_or_else(|| ReleaseError::Blocked("git cat-file --batch deadline unrepresentable".to_owned()))?;
    let mut cmd = prepare_git_command(repo, &["cat-file", "--batch"], &[], limits);
    let prog = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None).map_err(|e| ReleaseError::Blocked(format!("git cat-file --batch isolation failed ({prog}): {e}")))?;
    let mut child = cmd.spawn().map_err(|e| ReleaseError::Blocked(format!("git cat-file --batch failed to start ({prog}): {e}")))?;
    let (pgid, guard) = (child.id(), Arc::new((Mutex::new((Some(child.id()), false)), Condvar::new())));
    let guard_w = Arc::clone(&guard);
    let watchdog = std::thread::spawn(move || {
        let mut st = guard_w.0.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(id) = st.0 {
            let rem = deadline.remaining();
            if rem.is_zero() { st.1 = true; let _ = fleetd_infra::isolation::kill_process_group(id); break; }
            st = guard_w.1.wait_timeout(st, rem).unwrap_or_else(PoisonError::into_inner).0;
        }
    });
    let res: Result<usize, ReleaseError> = (|| {
        let (mut stdin, stdout) = (child.stdin.take().ok_or_else(|| ReleaseError::Blocked("git cat-file stdin unavailable".to_owned()))?, child.stdout.take().ok_or_else(|| ReleaseError::Blocked("git cat-file stdout unavailable".to_owned()))?);
        let (mut reader, mut read_count, mut header) = (BufReader::new(stdout), 0usize, String::new());
        for oid in oids {
            writeln!(stdin, "{oid}").and_then(|()| stdin.flush()).map_err(|e| ReleaseError::Blocked(format!("cat-file write failed: {e}")))?;
            header.clear();
            if reader.read_line(&mut header).map_err(|e| ReleaseError::Blocked(format!("cat-file header read failed: {e}")))? == 0 {
                return Err(ReleaseError::Blocked(format!("git cat-file --batch EOF reading {oid}")));
            }
            let parts: Vec<&str> = header.split_whitespace().collect();
            if parts.len() != 3 || parts[0] != oid.as_str() { return Err(ReleaseError::Blocked(format!("git cat-file could not read {oid}"))); }
            let size: usize = parts[2].parse().map_err(|_| ReleaseError::Blocked(format!("invalid object size: {}", header.trim())))?;
            let (mut body, mut nl) = (vec![0u8; size], [0u8; 1]);
            reader.read_exact(&mut body).and_then(|()| reader.read_exact(&mut nl)).map_err(|_| ReleaseError::Blocked("truncated git cat-file --batch stream".to_owned()))?;
            read_count += 1;
            on_obj(parts[0], parts[1], body);
        }
        Ok(read_count)
    })();
    let status = loop {
        let mut st = guard.0.lock().unwrap_or_else(PoisonError::into_inner);
        let wait_res = if res.is_err() || st.1 || deadline.is_expired() { st.1 |= res.is_ok() && deadline.is_expired(); None } else { Some(child.try_wait()) };
        match wait_res {
            Some(Ok(Some(s))) => { st.0 = None; guard.1.notify_one(); break Ok(s); }
            Some(Ok(None)) => { drop(st); std::thread::sleep(Duration::from_millis(5).min(deadline.remaining())); }
            other => {
                let _ = fleetd_infra::isolation::kill_process_group(pgid);
                let _ = child.kill();
                st.0 = None; guard.1.notify_one(); drop(st);
                let reaped = child.wait().map_err(|e| ReleaseError::Blocked(format!("git cat-file wait failed: {e}")));
                break match other { Some(Err(e)) => Err(ReleaseError::Blocked(format!("git cat-file wait failed: {e}"))), _ => reaped };
            }
        }
    };
    let _ = watchdog.join();
    if guard.0.lock().unwrap_or_else(PoisonError::into_inner).1 {
        return Err(ReleaseError::Blocked(format!("git cat-file --batch timed out after {}s", timeout.as_secs())));
    }
    let (read_count, status) = (res?, status?);
    if !status.success() { return Err(ReleaseError::Blocked(format!("git cat-file --batch exited {:?}", status.code()))); }
    Ok(read_count)
}

fn collect_pre_replace_oids(
    by_path: &BTreeMap<String, TreeEntry>,
    manifest: &ExportManifest,
    already_have: &BTreeMap<String, Vec<u8>>,
) -> BTreeSet<String> {
    let mut oids = BTreeSet::new();
    let mut add = |entry: &TreeEntry| {
        if entry.kind == "blob" && !already_have.contains_key(&entry.oid) {
            oids.insert(entry.oid.clone());
        }
    };
    for row in &manifest.replace {
        if !row.edits.is_empty() {
            if let Some(entry) = by_path.get(&row.from) {
                add(entry);
            }
        }
    }
    for special in [scrub::SECRET_ADMIT, graph::DECLARATION, graph::REACH_PROGRAM] {
        if let Some(entry) = by_path.get(special) {
            add(entry);
        }
    }
    // Match graph::graph_checks (graph.rs:343-378): only when gated_omissions is non-empty AND
    // the source carries a non-symlink reach.json blob does graph_checks pass the full source tree
    // to land/reach.py.
    if !manifest.gated_omissions.is_empty()
        && by_path
            .get(graph::DECLARATION)
            .is_some_and(|e| e.kind == "blob" && e.mode != "120000")
    {
        for entry in by_path.values() {
            if entry.kind == "blob" && entry.mode != "120000" {
                add(entry);
            }
        }
    }
    oids
}

fn collect_transform_and_check_oids(
    kept: &BTreeMap<String, TreeEntry>,
    manifest: &ExportManifest,
    already_have: &BTreeMap<String, Vec<u8>>,
) -> BTreeSet<String> {
    let mut oids = BTreeSet::new();
    let mut add = |entry: &TreeEntry| {
        if entry.kind == "blob" && !already_have.contains_key(&entry.oid) {
            oids.insert(entry.oid.clone());
        }
    };
    let graph_export_needs_all = kept
        .get(graph::DECLARATION)
        .is_some_and(|e| e.kind == "blob" && e.mode != "120000");
    for (path, entry) in kept {
        if entry.kind != "blob" {
            continue;
        }
        let needs_bytes = graph_export_needs_all
            || path.ends_with(".py")
            || path.ends_with("Cargo.toml")
            || checks::is_kept_client_patch(path)
            || manifest.refs.as_ref().is_some_and(|refs| {
                entry.mode != "120000"
                    && refs.kinds.iter().any(|k| path.ends_with(k))
                    && !refs.archives.iter().any(|a| rule_covers(a, path))
            });
        if needs_bytes {
            add(entry);
        }
    }
    oids
}

/// Compute (or write with `write=true`) OIDs for `items` in ONE batched `git hash-object --stdin-paths` spawn.
fn hash_blobs_batch(
    repo: &Path,
    items: &[&[u8]],
    write: bool,
    limits: &ResourceLimits,
) -> Result<Vec<String>, ReleaseError> {
    use std::os::unix::ffi::OsStrExt;
    if items.is_empty() { return Ok(Vec::new()); }
    if items.len() == 1 {
        let args: &[&str] = if write { &["hash-object", "--no-filters", "-w", "--stdin"] } else { &["hash-object", "--no-filters", "--stdin"] };
        let ran = git_cmd_with_limits(repo, args, Some(items[0]), &[], limits)?;
        if !ran.ok() { return Err(ReleaseError::Blocked(format!("git hash-object failed: {}", ran.err_text().trim()))); }
        return Ok(vec![ran.out_text().trim().to_owned()]);
    }
    let tmp = TempDirGuard::new("export-blobs", limits.tmp_dir.as_deref())?;
    let mut paths_in = Vec::new();
    for (idx, body) in items.iter().enumerate() {
        let f = tmp.path().join(format!("b{idx}"));
        fs::write(&f, body).map_err(|e| ReleaseError::Blocked(format!("write temp blob {}: {e}", f.display())))?;
        paths_in.extend_from_slice(f.as_os_str().as_bytes());
        paths_in.push(b'\n');
    }
    // --no-filters: the target's gitattributes and filter.<d>.clean config name programs the export must never run.
    let args: &[&str] = if write { &["hash-object", "--no-filters", "-w", "--stdin-paths"] } else { &["hash-object", "--no-filters", "--stdin-paths"] };
    let ran = git_cmd_with_limits(repo, args, Some(&paths_in), &[], limits)?;
    if !ran.ok() { return Err(ReleaseError::Blocked(format!("git hash-object --stdin-paths failed: {}", ran.err_text().trim()))); }
    let oids: Vec<String> = ran.out_text().lines().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()).collect();
    if oids.len() != items.len() {
        return Err(ReleaseError::Blocked(format!("git hash-object returned {} oids for {} blobs", oids.len(), items.len())));
    }
    Ok(oids)
}

pub(crate) fn short_oid(s: &str) -> &str {
    s.char_indices().nth(12).map_or(s, |(i, _)| &s[..i])
}

fn render_public_card(source: &str, when_utc: &str, kept_count: usize, excluded_count: usize, pull: Option<&str>) -> String {
    let pull_note = match pull.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("Composed pull: {p}."),
        None => "Composed pull: deliberately unnamed (this public copy is a standalone single-tree export with no external composition).".to_owned(),
    };
    format!(
        "# What Goes Public\n\nGenerated clean-history export of `{}` ({when_utc}).\n\n- Shipped files: {kept_count}\n- Excluded working files: {excluded_count}\n- {pull_note}\n",
        short_oid(source)
    )
}

fn parse_git_tree(body: &[u8], raw_oid_len: usize) -> Option<Vec<(String, String, String)>> {
    if raw_oid_len == 0 { return None; }
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let sp = body[pos..].iter().position(|&b| b == b' ')?;
        let mode = std::str::from_utf8(&body[pos..pos + sp]).ok()?.to_owned();
        pos += sp + 1;
        let nul = body[pos..].iter().position(|&b| b == 0)?;
        let name = String::from_utf8_lossy(&body[pos..pos + nul]).into_owned();
        pos += nul + 1;
        if pos + raw_oid_len > body.len() { return None; }
        let oid = fleetd_infra::crypto::hex_encode(&body[pos..pos + raw_oid_len]);
        pos += raw_oid_len;
        entries.push((mode, name, oid));
    }
    Some(entries)
}

fn extract_commit_tree_oid(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    for line in text.lines() {
        if line.is_empty() { break; }
        if let Some(rest) = line.strip_prefix("tree ") {
            let oid = rest.trim();
            if !oid.is_empty() && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(oid.to_ascii_lowercase());
            }
        }
    }
    None
}

fn extract_tag_target(body: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(body).ok()?;
    let (mut obj_oid, mut obj_type) = (None, None);
    for line in text.lines() {
        if line.is_empty() { break; }
        if let Some(rest) = line.strip_prefix("object ") {
            obj_oid = Some(rest.trim().to_ascii_lowercase());
        } else if let Some(rest) = line.strip_prefix("type ") {
            obj_type = Some(rest.trim().to_owned());
        }
    }
    Some((obj_type?, obj_oid?))
}

fn collect_target_blob_entries(
    root_trees: &BTreeSet<String>,
    trees: &BTreeMap<String, Vec<(String, String, String)>>,
    wanted_oids: &BTreeSet<&str>,
) -> Option<BTreeMap<String, BTreeSet<(String, String)>>> {
    let mut out: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    let mut visited: BTreeSet<(String, String)> = BTreeSet::new();
    let mut stack: Vec<(String, String)> = root_trees.iter().map(|t| (t.clone(), String::new())).collect();
    while let Some((tree_oid, prefix)) = stack.pop() {
        if !visited.insert((tree_oid.clone(), prefix.clone())) { continue; }
        let entries = trees.get(&tree_oid)?;
        for (mode, name, child_oid) in entries {
            let full_path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            if mode == "40000" || mode == "040000" {
                stack.push((child_oid.clone(), full_path));
            } else if wanted_oids.contains(child_oid.as_str()) {
                out.entry(child_oid.clone()).or_default().insert((mode.clone(), full_path));
            }
        }
    }
    Some(out)
}

/// Audit all existing objects reachable from refs in `target` bare repo before writing (gen3 scripts/export.py:
/// every object reachable from any target ref is checked with the same privacy policy, streaming one blob at a time).
fn audit_target_history(target: &Path, cfg: &scrub::ScrubConfig<'_>, limits: &ResourceLimits) -> Vec<ScrubFinding> {
    let fail = |msg: &str| vec![ScrubFinding::new(ScrubClass::HistoryResidue, target.display().to_string(), msg)];
    if git_stdout_limits(target, &["rev-parse", "--is-shallow-repository"], limits).ok().as_deref() == Some("true") {
        return fail("shallow target history cannot be fully checked; nothing was written");
    }
    let Ok(refs_ran) = git_cmd_with_limits(target, &["for-each-ref", "--format=%(objecttype) %(objectname) %(refname)"], None, &[], limits) else {
        return fail("target refs could not be read; no target writes attempted");
    };
    if !refs_ran.ok() { return fail("target refs could not be read; no target writes attempted"); }
    let refs: Vec<(String, String, String)> = refs_ran.out_text().lines()
        .filter_map(|l| {
            let mut parts = l.trim().splitn(3, ' ');
            Some((parts.next()?.to_owned(), parts.next()?.to_owned(), parts.next()?.to_owned()))
        })
        .collect();
    if refs.is_empty() { return Vec::new(); }
    let Ok(rev_ran) = git_cmd_with_limits(target, &["--no-replace-objects", "rev-list", "--all", "--objects"], None, &[], limits) else {
        return fail("target objects could not be enumerated; no target writes attempted");
    };
    if !rev_ran.ok() { return fail("target objects could not be enumerated; no target writes attempted"); }
    let (mut oids, mut oid_paths) = (BTreeSet::new(), BTreeMap::new());
    let (mut root_trees, mut direct_blob_oids) = (BTreeSet::new(), BTreeSet::new());
    for (obj_type, oid, _) in &refs {
        oids.insert(oid.clone());
        if obj_type == "tree" { root_trees.insert(oid.clone()); }
        if obj_type == "blob" { direct_blob_oids.insert(oid.clone()); }
    }
    for line in rev_ran.out_text().lines() {
        let (oid, path) = line.split_once(' ').unwrap_or((line, ""));
        if oid.is_empty() { continue; }
        oids.insert(oid.to_owned());
        if !path.is_empty() { oid_paths.entry(oid.to_owned()).or_insert_with(|| path.to_owned()); }
    }
    let approved = cfg.lists.approved_spans(cfg.reviewed_name_spans);
    let approved_paths: BTreeSet<&str> = approved.iter().map(|r| r.path.as_str()).collect();
    let (mut refusals, mut warnings) = (Vec::new(), Vec::new());
    let (names, needles) = (cfg.lists.names_slice(), cfg.lists.needles_slice());
    let mut scan_with_sites = |seen: String, body: &[u8], sites: &[(usize, usize, usize)], refusals: &mut Vec<ScrubFinding>| {
        let before = refusals.len();
        if sites.is_empty() {
            scrub::scrub_bytes(&seen, "100644", body, cfg, refusals, &mut warnings);
        } else {
            scrub::scrub_bytes_with_sites(&seen, "100644", body, cfg, sites, refusals, &mut warnings);
        }
        for f in &mut refusals[before..] {
            f.detail = format!("{} -> {}", f.class.code(), f.detail);
            f.class = ScrubClass::HistoryResidue;
        }
    };
    for (_, _, refname) in &refs {
        scan_with_sites(format!("(target ref {})", scrub::mask_sensitive(refname, names, needles)), refname.as_bytes(), &[], &mut refusals);
    }
    for path in oid_paths.values().collect::<BTreeSet<_>>() {
        scan_with_sites(format!("(target history path {})", scrub::mask_sensitive(path, names, needles)), path.as_bytes(), &[], &mut refusals);
    }
    let mut trees: BTreeMap<String, Vec<(String, String, String)>> = BTreeMap::new();
    let mut deferred_approved_blobs: Vec<(String, Vec<u8>)> = Vec::new();
    let mut tree_walk_ok = true;
    let mut seen_count = 0usize;
    let stream_res = stream_git_objects(target, &oids, limits, |oid, kind, body| {
        seen_count += 1;
        if !approved.is_empty() {
            if kind == "tree" {
                match parse_git_tree(&body, oid.len() / 2) {
                    Some(entries) => { trees.insert(oid.to_owned(), entries); }
                    None => { tree_walk_ok = false; }
                }
                return;
            }
            if kind == "commit" {
                match extract_commit_tree_oid(&body) {
                    Some(tree_oid) => { root_trees.insert(tree_oid); }
                    None => { tree_walk_ok = false; }
                }
            } else if kind == "tag" {
                if let Some((t_kind, t_oid)) = extract_tag_target(&body) {
                    if t_kind == "tree" { root_trees.insert(t_oid); }
                    else if t_kind == "blob" { direct_blob_oids.insert(t_oid); }
                }
            } else if kind == "blob" && oid_paths.get(oid).is_some_and(|p| approved_paths.contains(p.as_str())) {
                deferred_approved_blobs.push((oid.to_owned(), body));
                return;
            }
        } else if kind == "tree" {
            return;
        }
        let seen = match oid_paths.get(oid) {
            Some(p) if kind == "blob" => format!("(target history {})", scrub::mask_sensitive(p, names, needles)),
            _ => format!("(target history {kind} {})", short_oid(oid)),
        };
        scan_with_sites(seen, &body, &[], &mut refusals);
    });
    if !deferred_approved_blobs.is_empty() {
        let wanted: BTreeSet<&str> = deferred_approved_blobs.iter().map(|(o, _)| o.as_str()).collect();
        let blob_entries = tree_walk_ok.then(|| collect_target_blob_entries(&root_trees, &trees, &wanted)).flatten();
        for (oid, body) in deferred_approved_blobs {
            let seen = match oid_paths.get(&oid) {
                Some(p) => format!("(target history {})", scrub::mask_sensitive(p, names, needles)),
                None => format!("(target history blob {})", short_oid(&oid)),
            };
            let mut sites: Vec<(usize, usize, usize)> = Vec::new();
            if !direct_blob_oids.contains(&oid) {
                if let Some(entries) = blob_entries.as_ref().and_then(|m| m.get(&oid)).filter(|e| !e.is_empty()) {
                    let digest = fleetd_infra::crypto::sha256_hex(&body);
                    let mut common: Option<BTreeSet<(usize, usize, usize)>> = None;
                    for (mode, path) in entries {
                        let matched: BTreeSet<(usize, usize, usize)> = approved.iter()
                            .filter(|r| mode == "100644" && r.mode == "100644" && r.path == *path && r.sha256 == digest)
                            .map(|r| (r.line, r.start, r.end))
                            .collect();
                        common = Some(match common {
                            None => matched,
                            Some(prev) => prev.intersection(&matched).copied().collect(),
                        });
                    }
                    if let Some(c) = common {
                        sites.extend(c);
                    }
                }
            }
            scan_with_sites(seen, &body, &sites, &mut refusals);
        }
    }
    if let Err(err) = stream_res {
        refusals.extend(fail(&format!("target objects could not be completely read ({err}); no target writes attempted")));
    } else if seen_count < oids.len() {
        refusals.extend(fail("target objects could not be completely read; no target writes attempted"));
    }
    refusals
}

/// Copy all unmodified source blobs via ONE `pack-objects` -> `index-pack`, write any synthetic/transformed
/// blobs via ONE `hash-object -w --stdin-paths`, build the full tree via ONE `update-index` + `write-tree`,
/// and create the parentless commit in ONE `commit-tree` (O(1) spawns regardless of file count).
#[allow(clippy::too_many_arguments)]
fn write_parentless_commit(
    source_repo: &Path,
    target: &Path,
    kept: &BTreeMap<String, TreeEntry>,
    blobs: &BTreeMap<String, Vec<u8>>,
    synthetic_oids: &BTreeSet<String>,
    author: &ManifestAuthor,
    when_epoch: i64,
    message: &str,
    limits: &ResourceLimits,
) -> Result<String, ReleaseError> {
    let mut source_oids = BTreeSet::new();
    let mut synth_list: Vec<String> = Vec::new();
    let mut synth_seen = BTreeSet::new();
    for entry in kept.values() {
        if synthetic_oids.contains(&entry.oid) {
            if synth_seen.insert(entry.oid.clone()) { synth_list.push(entry.oid.clone()); }
        } else {
            source_oids.insert(entry.oid.clone());
        }
    }
    if !source_oids.is_empty() {
        let mut pack_in = Vec::with_capacity(source_oids.len() * 41);
        for oid in &source_oids {
            pack_in.extend_from_slice(oid.as_bytes());
            pack_in.push(b'\n');
        }
        let pack = git_cmd_with_limits(source_repo, &["pack-objects", "--stdout"], Some(&pack_in), &[], limits)?;
        if !pack.ok() { return Err(ReleaseError::Blocked(format!("git pack-objects failed: {}", pack.err_text().trim()))); }
        let idx = git_cmd_with_limits(target, &["index-pack", "--stdin"], Some(&pack.out), &[], limits)?;
        if !idx.ok() { return Err(ReleaseError::Blocked(format!("git index-pack failed: {}", idx.err_text().trim()))); }
    }
    if !synth_list.is_empty() {
        let mut bodies: Vec<&[u8]> = Vec::with_capacity(synth_list.len());
        for oid in &synth_list {
            let body = blobs.get(oid).ok_or_else(|| ReleaseError::Blocked(format!("missing synthetic blob bytes for {oid}")))?;
            bodies.push(body.as_slice());
        }
        let written = hash_blobs_batch(target, &bodies, true, limits)?;
        for (expected, got) in synth_list.iter().zip(written.iter()) {
            if expected != got {
                return Err(ReleaseError::Blocked(format!("synthetic blob oid mismatch: expected {expected}, wrote {got}")));
            }
        }
    }
    let idx_dir = TempDirGuard::new("export-index", limits.tmp_dir.as_deref())?;
    let idx_path = idx_dir.path().join("index").to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", idx_path.as_str())];
    let mut entries = Vec::with_capacity(kept.len() * 64);
    for (path, entry) in kept {
        entries.extend_from_slice(format!("{} {}\t{}", entry.mode, entry.oid, path).as_bytes());
        entries.push(0);
    }
    let up_idx = git_cmd_with_limits(target, &["update-index", "-z", "--index-info"], Some(&entries), &idx_env, limits)?;
    if !up_idx.ok() { return Err(ReleaseError::Blocked(format!("git update-index failed: {}", up_idx.err_text().trim()))); }
    let wt = git_cmd_with_limits(target, &["write-tree"], None, &idx_env, limits)?;
    if !wt.ok() { return Err(ReleaseError::Blocked(format!("git write-tree failed: {}", wt.err_text().trim()))); }
    let root_tree = wt.out_text().trim().to_owned();
    let date = format!("{when_epoch} +0000");
    let env = [
        ("GIT_AUTHOR_NAME", author.name.as_str()), ("GIT_AUTHOR_EMAIL", author.email.as_str()),
        ("GIT_AUTHOR_DATE", date.as_str()), ("GIT_COMMITTER_NAME", author.name.as_str()),
        ("GIT_COMMITTER_EMAIL", author.email.as_str()), ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    let ran = git_cmd_with_limits(target, &["-c", "i18n.commitEncoding=UTF-8", "commit-tree", &root_tree], Some(message.as_bytes()), &env, limits)?;
    if !ran.ok() { return Err(ReleaseError::Blocked(format!("git commit-tree failed: {}", ran.err_text().trim()))); }
    Ok(ran.out_text().trim().to_owned())
}

fn verify_exported_commit(target: &Path, commit: &str, kept: &BTreeMap<String, TreeEntry>, limits: &ResourceLimits) -> Result<(), ReleaseError> {
    let parents = git_stdout_limits(target, &["rev-list", "--parents", "-n", "1", commit], limits)?;
    let tokens: Vec<&str> = parents.split_whitespace().collect();
    if tokens.len() != 1 || tokens[0] != commit {
        return Err(ReleaseError::Blocked(format!("export verification failed: commit {commit} is not parentless ({parents})")));
    }
    let actual = read_git_tree(target, commit, limits)?;
    if actual.len() != kept.len()
        || !kept.iter().all(|(p, e)| actual.get(p).is_some_and(|a| a.mode == e.mode && a.kind == e.kind && a.oid == e.oid))
    {
        return Err(ReleaseError::Blocked(format!("export verification failed: {} files do not match expected kept tree ({})", actual.len(), kept.len())));
    }
    Ok(())
}

/// Run a certified export check or clean-history bare-repo export.
pub fn export_tree(opts: &ExportOptions) -> Result<ExportOutcome, ReleaseError> {
    export_tree_with_verdict_cache_entries(opts, blobcache::VERDICT_CACHE_DEFAULT_ENTRIES)
}

/// Run a certified export check or clean-history bare-repo export with an explicit
/// `export.verdict_cache_entries` bound (`0` disables verdict caching).
pub fn export_tree_with_verdict_cache_entries(
    opts: &ExportOptions,
    verdict_cache_entries: usize,
) -> Result<ExportOutcome, ReleaseError> {
    export_tree_with_disk_verdicts(opts, verdict_cache_entries, None)
}

/// Run a certified export check or clean-history bare-repo export with an explicit
/// `export.verdict_cache_entries` bound (`0` disables verdict caching) and, when `disk_dir` is
/// `Some`, per-blob verdicts persisted under it (`<fleet global>/.state/export-verdicts` in
/// production) so a later process skips rescanning unchanged blobs. The disk records are keyed on
/// the same repo + content OID + path + mode + policy digest as the memory caches and are read or
/// written only under the same fail-closed gate (both lists cleanly read, caching enabled), so an
/// unreadable list can never be answered or stored from disk; a corrupt record is a miss.
pub fn export_tree_with_disk_verdicts(
    opts: &ExportOptions,
    verdict_cache_entries: usize,
    disk_dir: Option<&Path>,
) -> Result<ExportOutcome, ReleaseError> {
    let limits = ResourceLimits {
        verdict_cache_entries: verdict_cache_entries.min(blobcache::VERDICT_CACHE_MAX_ENTRIES),
        verdict_disk_dir: disk_dir.map(Path::to_path_buf),
        ..ResourceLimits::default()
    };
    match export_tree_with_runtime(opts, &limits, || Ok(()))? {
        ExportRunOutcome::Done(o) => Ok(o),
        ExportRunOutcome::Deferred(why) => Err(ReleaseError::Blocked(why)),
    }
}

pub(crate) fn export_tree_with_runtime<F>(
    opts: &ExportOptions,
    limits: &ResourceLimits,
    mut pre_ref_check: F,
) -> Result<ExportRunOutcome, ReleaseError>
where
    F: FnMut() -> Result<(), String>,
{
    let target_path = match &opts.target {
        Some(raw) => Some(validate_local_bare_target(raw, &opts.repo)?),
        None if opts.mode == ExportMode::Apply => {
            return Err(ReleaseError::Usage("apply export requires --to <local-bare-repo> (or pass --check / --dry-run)".to_owned()));
        }
        None => None,
    };
    if opts.sha.is_empty() || opts.sha.starts_with('-') || opts.sha.contains('\0') {
        return Err(ReleaseError::InvalidSha(opts.sha.clone()));
    }
    let full = git_stdout_limits(&opts.repo, &["rev-parse", "--verify", "--end-of-options", &format!("{}^{{commit}}", opts.sha)], limits)?;
    let repo_key = blobcache::repo_cache_key(&opts.repo);
    // Read both operator list files ONCE so cache keys and ScrubLists::from_raw see identical bytes.
    // An unreadable list yields None here so a cached pass can never mask UNKNOWN.
    let list_raw = scrub::LoadedListRaw::read(&opts.names_file, &opts.needles_file);
    let check_key = (opts.mode == ExportMode::Check && target_path.is_none() && limits.verdict_cache_entries > 0)
        .then(|| blobcache::CheckCacheKey::build_if_readable(opts, Arc::clone(&repo_key), &full, limits, &list_raw))
        .flatten();
    if let Some(key) = &check_key {
        if let Some(cached) = blobcache::check_cache_get(key) {
            return Ok(ExportRunOutcome::Done(cached));
        }
    }
    let by_path = read_git_tree(&opts.repo, &full, limits)?;
    let Some(manifest_entry) = by_path.get(MANIFEST_PATH) else {
        return Err(ReleaseError::ManifestInvalid(format!("{} has no {MANIFEST_PATH}: nothing says what ships", short_oid(&full))));
    };
    if manifest_entry.kind != "blob" {
        return Err(ReleaseError::ManifestInvalid(format!("could not read {MANIFEST_PATH} blob")));
    }
    let mut blobs = blobcache::read_git_blobs_cached(
        &opts.repo,
        &repo_key,
        &BTreeSet::from([manifest_entry.oid.clone()]),
        limits,
    )?;
    let manifest_raw = blobs
        .get(&manifest_entry.oid)
        .cloned()
        .ok_or_else(|| ReleaseError::ManifestInvalid(format!("could not read {MANIFEST_PATH} blob")))?;
    let manifest = ExportManifest::parse(&String::from_utf8_lossy(&manifest_raw))?;
    let lists = scrub::ScrubLists::from_raw(
        &opts.names_file,
        list_raw.names_raw.as_deref(),
        &opts.needles_file,
        list_raw.needles_raw.as_deref(),
        &manifest.author.email,
        opts.patterns_setting.as_deref(),
    );
    let (mut refusals, mut warnings) = (lists.list_refusals(), Vec::new());
    if lists.needles_empty {
        warnings.push(format!("{} lists no needles (documented opt-out): no needle was looked for", opts.needles_file.display()));
    }
    let all_paths: Vec<String> = by_path.keys().cloned().collect();
    let (decided, mut manifest_problems) = decide_manifest(&manifest, &all_paths, lists.names_slice(), lists.needles_slice());
    refusals.append(&mut manifest_problems);

    let (mut kept, mut excluded_count) = (BTreeMap::new(), 0usize);
    for (path, (is_kept, _)) in &decided {
        if *is_kept {
            if let Some(e) = by_path.get(path) { kept.insert(path.clone(), e.clone()); }
        } else {
            excluded_count += 1;
        }
    }
    // Stage A: fetch only structural/policy/replace-edit blobs into the compact BlobCache.
    let pre_replace_oids = collect_pre_replace_oids(&by_path, &manifest, &blobs);
    blobs.extend(blobcache::read_git_blobs_cached(&opts.repo, &repo_key, &pre_replace_oids, limits)?);
    let mut synthetic_oids = BTreeSet::new();
    let mut replacement_synth: Vec<(String, String, Vec<u8>)> = Vec::new();
    for row in &manifest.replace {
        match by_path.get(&row.from) {
            None => refusals.push(ScrubFinding::new(ScrubClass::StaleRule, &row.path, format!("replace takes {}, which {} does not track", row.from, short_oid(&full)))),
            Some(src_entry) => {
                let included = decided.get(&row.from).map(|(kept, _)| *kept);
                let stale = |detail: &str| ScrubFinding::new(ScrubClass::StaleRule,
                    scrub::mask_sensitive(&row.path, lists.names_slice(), lists.needles_slice()), detail);
                if row.path == row.from {
                    if included != Some(true) {
                        refusals.push(stale("same-path replacement requires an included file"));
                        continue;
                    }
                } else if included != Some(false) {
                    refusals.push(ScrubFinding::new(ScrubClass::ReplaceShipsSource, &row.from, format!("is shipped at {}, so it must be excluded as itself", row.path)));
                    continue;
                }
                if row.edits.is_empty() {
                    kept.insert(row.path.clone(), src_entry.clone());
                } else if src_entry.kind != "blob" || !matches!(src_entry.mode.as_str(), "100644" | "100755") {
                    refusals.push(stale("replace edits require a regular file"));
                } else if let Some(body) = blobs.get(&src_entry.oid) {
                    match apply_replace_edits(row, body, manifest.max_file_bytes) {
                        Ok(edited) => replacement_synth.push((row.path.clone(), src_entry.mode.clone(), edited)),
                        Err(err) => refusals.push(stale(&err)),
                    }
                } else {
                    refusals.push(stale("replace input blob could not be read"));
                }
            }
        }
    }
    let replacement_slices: Vec<&[u8]> = replacement_synth.iter().map(|(_, _, b)| b.as_slice()).collect();
    let replacement_oids = hash_blobs_batch(&opts.repo, &replacement_slices, false, limits)?;
    for ((path, mode, body), oid) in replacement_synth.into_iter().zip(replacement_oids) {
        synthetic_oids.insert(oid.clone());
        blobs.insert(oid.clone(), body);
        kept.insert(path, TreeEntry { mode, kind: "blob".to_owned(), oid });
    }

    // Resolve against the final replacement set, not manifest order or the host filesystem.
    for row in manifest.replace.iter().filter(|r| !r.edits.is_empty()) {
        let Some(before) = by_path.get(&row.from).and_then(|e| blobs.get(&e.oid)) else { continue };
        let Some(after) = kept.get(&row.path).and_then(|e| blobs.get(&e.oid)) else { continue };
        if let Some(line) = checks::dangling_edit_line(&row.path, before, after, &kept) {
            let path = scrub::mask_sensitive(&row.path, lists.names_slice(), lists.needles_slice());
            refusals.push(ScrubFinding::new(ScrubClass::DanglingRef, format!("{path}:{line}"),
                "replace edits introduced a file reference that does not resolve in the projected tree"));
        }
    }

    // Fetch transform/dangling-check blobs (`.py`, `Cargo.toml`, `manifest.refs`, or `reach.json`
    // graph census) through BlobCache after `manifest.replace` has projected the kept paths.
    let transform_oids = collect_transform_and_check_oids(&kept, &manifest, &blobs);
    blobs.extend(blobcache::read_git_blobs_cached(&opts.repo, &repo_key, &transform_oids, limits)?);

    // Transform `@source_only` tests before dangling-import, public-card, and scrub checks (Gen3 litany #9).
    let shipped_paths: BTreeSet<String> = kept.keys().cloned().collect();
    let mut pending_synth: Vec<(String, String, Vec<u8>)> = Vec::new();
    for (path, entry) in &kept {
        if entry.kind != "blob" || !path.starts_with("tests/") || !path.ends_with(".py") { continue; }
        let Some(body) = blobs.get(&entry.oid) else { continue };
        let (stripped, changed, mut probs) = checks::strip_source_only(path, body, &shipped_paths);
        refusals.append(&mut probs);
        if changed { pending_synth.push((path.clone(), entry.mode.clone(), stripped)); }
    }
    let when_epoch: i64 = git_stdout_limits(&opts.repo, &["log", "-1", "--format=%ct", &full], limits)?.parse().unwrap_or(0);
    let when_utc = fleetd_infra::time::UtcTimestamp::from_unix_parts(when_epoch, 0)
        .map(fleetd_infra::time::UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
    let card_bytes = render_public_card(&full, &when_utc, kept.len() + 1, excluded_count, opts.pull_label.as_deref()).into_bytes();
    pending_synth.push((PUBLIC_CARD_PATH.to_owned(), "100644".to_owned(), card_bytes));

    let synth_slices: Vec<&[u8]> = pending_synth.iter().map(|(_, _, b)| b.as_slice()).collect();
    let synth_oids_vec = hash_blobs_batch(&opts.repo, &synth_slices, false, limits)?;
    for ((path, mode, body), oid) in pending_synth.into_iter().zip(synth_oids_vec) {
        synthetic_oids.insert(oid.clone());
        blobs.insert(oid.clone(), body);
        kept.insert(path, TreeEntry { mode, kind: "blob".to_owned(), oid });
    }

    // The graph half (gen3 graph_checks): the gated omissions and the reach ratchet. It runs before the scrub, so the scan
    // reads the reach.json the export ships (gen3 scans its first projection and ships the ratchet's).
    let found = graph::graph_checks(&by_path, &kept, &blobs, &manifest, &full, limits);
    refusals.extend(found.refusals);
    if let Some(decl) = found.shipped_declaration {
        if kept.get(graph::DECLARATION).and_then(|e| blobs.get(&e.oid)) != Some(&decl) {
            let oid = hash_blobs_batch(&opts.repo, &[decl.as_slice()], false, limits)?.remove(0);
            synthetic_oids.insert(oid.clone());
            blobs.insert(oid.clone(), decl);
            kept.insert(graph::DECLARATION.to_owned(), TreeEntry { mode: "100644".to_owned(), kind: "blob".to_owned(), oid });
        }
    }

    // The manifest excludes each crate's `tests/` while its `Cargo.toml` ships verbatim, so an exported tree
    // declares integration tests whose `path` the export withheld and cargo refuses the whole build. Drop those
    // tables before the scrub and the dangling checks read the bytes the export actually ships.
    let (target_synth, targets_dropped) = checks::strip_unshipped_test_targets(&kept, &blobs);
    if targets_dropped > 0 {
        let slices: Vec<&[u8]> = target_synth.iter().map(|(_, _, b)| b.as_slice()).collect();
        let oids = hash_blobs_batch(&opts.repo, &slices, false, limits)?;
        for ((path, mode, body), oid) in target_synth.into_iter().zip(oids) {
            synthetic_oids.insert(oid.clone());
            blobs.insert(oid.clone(), body);
            kept.insert(path, TreeEntry { mode, kind: "blob".to_owned(), oid });
        }
        let shown = scrub::mask_sensitive("crate Cargo.toml", lists.names_slice(), lists.needles_slice());
        warnings.push(format!("dropped {targets_dropped} [[test]] target(s) whose path the export does not ship from {shown}; what ships declares only the test files it carries"));
    }

    let private_policy = !manifest.reviewed_name_spans.is_empty() || manifest.replace.iter().any(|r| !r.edits.is_empty());
    if private_policy && kept.values().any(|entry| entry.oid == manifest_entry.oid) {
        return Err(ReleaseError::ManifestInvalid(format!("{MANIFEST_PATH}: source-only review policy would ship")));
    }
    let secret_admit_raw = by_path
        .get(scrub::SECRET_ADMIT)
        .and_then(|e| blobs.get(&e.oid))
        .map(Vec::as_slice);
    let admitted_secrets = secret_admit_raw
        .map(|b| scrub::parse_secret_admissions(&String::from_utf8_lossy(b)))
        .unwrap_or_default();
    let (tailnet_fixtures, hostname_fixtures, estate_allowed) = (manifest.tailnet_fixtures(), manifest.hostname_fixture_set(), manifest.estate_allowed_set());
    let scrub_cfg = scrub::ScrubConfig {
        lists: &lists, admitted_secrets: &admitted_secrets, max_file_bytes: manifest.max_file_bytes,
        tailnet_fixtures: &tailnet_fixtures, hostname_fixtures: &hostname_fixtures,
        estate_allowed: &estate_allowed, require_licence: true,
        reviewed_name_spans: &manifest.reviewed_name_spans,
    };
    // Stage B: look up per-blob scrub verdicts under the complete policy digest (only when both
    // lists read cleanly and parsed without error, and verdict caching is enabled).
    let policy_digest = (limits.verdict_cache_entries > 0
        && list_raw.both_readable()
        && lists.names.is_ok()
        && lists.needles.is_ok())
    .then(|| {
        let names_sha = list_raw.names_sha256.as_deref()?;
        let needles_sha = list_raw.needles_sha256.as_deref()?;
        Some(blobcache::scrub_policy_digest(
            names_sha,
            needles_sha,
            &manifest_raw,
            opts.patterns_setting.as_deref(),
            &lists.owner_needles,
            secret_admit_raw,
        ))
    })
    .flatten();
    let disk = limits.verdict_disk_dir.as_deref().and_then(verdictdisk::VerdictDisk::open);
    let cached_verdicts = match &policy_digest {
        Some(pd) => {
            let lookup: Vec<(&str, &str, &str)> = kept
                .iter()
                .filter(|(_, e)| e.kind == "blob" && !synthetic_oids.contains(&e.oid))
                .map(|(p, e)| (p.as_str(), e.mode.as_str(), e.oid.as_str()))
                .collect();
            blobcache::scrub_verdict_get_many(&repo_key, pd, &lookup, limits.verdict_cache_entries, disk.as_ref())
        }
        None => std::collections::HashMap::new(),
    };
    let mut scrub_miss_oids = BTreeSet::new();
    for (path, entry) in &kept {
        if entry.kind == "blob"
            && !cached_verdicts.contains_key(path)
            && !blobs.contains_key(&entry.oid)
        {
            scrub_miss_oids.insert(entry.oid.clone());
        }
    }
    if !scrub_miss_oids.is_empty() {
        // Stream only scrub-verdict cache misses into this call's local map (dropped on return so
        // 66+ MB of raw scrub-only blobs are never pinned in BlobCache RSS).
        stream_git_objects(&opts.repo, &scrub_miss_oids, limits, |oid, kind, body| {
            if kind == "blob" {
                blobs.insert(oid.to_owned(), body);
            }
        })?;
    }
    let mut report = if let Some(pd) = &policy_digest {
        let (rep, newly_computed) =
            scrub::scrub_tree_with_verdicts(&kept, &blobs, &scrub_cfg, &cached_verdicts);
        let to_cache: Vec<_> = newly_computed
            .into_iter()
            .filter(|(_, _, oid, _)| !synthetic_oids.contains(oid))
            .collect();
        blobcache::scrub_verdict_insert_many(&repo_key, pd, to_cache, limits.verdict_cache_entries, disk.as_ref());
        rep
    } else {
        scrub::scrub_tree(&kept, &blobs, &scrub_cfg)
    };
    refusals.append(&mut report.refusals);
    warnings.append(&mut report.warnings);
    let identity = format!("{} <{}>", manifest.author.name, manifest.author.email);
    scrub::scrub_bytes("(export identity)", "100644", identity.as_bytes(), &scrub_cfg, &mut refusals, &mut warnings);

    let source_path_set: BTreeSet<String> = by_path.keys().cloned().collect();
    let source_blob_set: BTreeSet<String> = by_path.iter().filter(|(_, e)| e.kind == "blob").map(|(p, _)| p.clone()).collect();
    refusals.extend(checks::dangling_imports(&kept, &blobs, &source_blob_set, &found.gated));
    refusals.extend(checks::dangling_kept_client_patches(&kept, &blobs));
    if let Some(refs_cfg) = &manifest.refs {
        refusals.extend(checks::dangling_refs(refs_cfg, &kept, &blobs, &source_path_set, lists.names_slice(), lists.needles_slice()));
    }
    if let Some(target) = &target_path { refusals.extend(audit_target_history(target, &scrub_cfg, limits)); }

    let kept_bytes: usize = kept
        .iter()
        .filter(|(_, e)| e.kind == "blob")
        .filter_map(|(p, e)| {
            cached_verdicts
                .get(p)
                .map(|v| v.blob_len)
                .or_else(|| blobs.get(&e.oid).map(Vec::len))
        })
        .sum();
    if !refusals.is_empty() {
        let summary = format!("REFUSED: {} check(s) failed for {}; nothing was written", refusals.len(), short_oid(&full));
        let outcome = ExportOutcome { ok: false, source: full, commit: None, tag: None, already_exported: false, written: false, kept_files: kept.len(), kept_bytes, excluded_files: excluded_count, refusals, warnings, summary };
        if let Some(key) = check_key {
            blobcache::check_cache_put(key, outcome.clone());
        }
        return Ok(ExportRunOutcome::Done(outcome));
    }
    if opts.mode == ExportMode::Check {
        let summary = format!("checks passed (--check/--dry-run: {} files, {} bytes; nothing written)", kept.len(), kept_bytes);
        let outcome = ExportOutcome { ok: true, source: full, commit: None, tag: None, already_exported: false, written: false, kept_files: kept.len(), kept_bytes, excluded_files: excluded_count, refusals: Vec::new(), warnings, summary };
        if let Some(key) = check_key {
            blobcache::check_cache_put(key, outcome.clone());
        }
        return Ok(ExportRunOutcome::Done(outcome));
    }

    let target = target_path.expect("validated above for Apply mode");
    let tag_short = format!("export-{}", short_oid(&full));
    let tag_ref = format!("refs/tags/{tag_short}");
    let existing = git_cmd_with_limits(&target, &["rev-parse", "--verify", "-q", &format!("{tag_ref}^{{commit}}")], None, &[], limits)?;
    if existing.ok() {
        let commit = existing.out_text().trim().to_owned();
        verify_exported_commit(&target, &commit, &kept, limits)?;
        let summary = format!("already exported: {tag_short} is {commit}");
        return Ok(ExportRunOutcome::Done(ExportOutcome { ok: true, source: full, commit: Some(commit), tag: Some(tag_short), already_exported: true, written: false, kept_files: kept.len(), kept_bytes, excluded_files: excluded_count, refusals: Vec::new(), warnings, summary }));
    }
    let prev = git_cmd_with_limits(&target, &["rev-parse", "--verify", "-q", "refs/heads/main^{commit}"], None, &[], limits)?;
    let previous = if prev.ok() { prev.out_text().trim().to_owned() } else { "0".repeat(full.len()) };
    let mut message = format!("export of {}\n\nSource: {full}\n", short_oid(&full));
    if let Some(checker) = kept.get(CHECKER_PATH) {
        message.push_str(&format!("\nchecker {CHECKER_PATH} {}\n", checker.oid));
    }
    let commit = write_parentless_commit(&opts.repo, &target, &kept, &blobs, &synthetic_oids, &manifest.author, when_epoch, &message, limits)?;
    verify_exported_commit(&target, &commit, &kept, limits)?;
    // Recheck canary/hold right before moving refs (task/12632): abort cleanly if a hold opened mid-export.
    if let Err(hold) = pre_ref_check() {
        return Ok(ExportRunOutcome::Deferred(hold));
    }
    let updates = format!("start\noption no-deref\nupdate refs/heads/main {commit} {previous}\ncreate {tag_ref} {commit}\nprepare\ncommit\n");
    let up = git_cmd_with_limits(&target, &["update-ref", "--stdin"], Some(updates.as_bytes()), &[], limits)?;
    if !up.ok() { return Err(ReleaseError::Blocked(format!("git update-ref failed: {}", up.err_text().trim()))); }
    let sym = git_cmd_with_limits(&target, &["symbolic-ref", "HEAD", "refs/heads/main"], None, &[], limits)?;
    if !sym.ok() { return Err(ReleaseError::Blocked(format!("git symbolic-ref HEAD failed: {}", sym.err_text().trim()))); }
    let summary = format!("exported {full} as {commit} on main (root), tagged {tag_short}");
    Ok(ExportRunOutcome::Done(ExportOutcome { ok: true, source: full, commit: Some(commit), tag: Some(tag_short), already_exported: false, written: true, kept_files: kept.len(), kept_bytes, excluded_files: excluded_count, refusals: Vec::new(), warnings, summary }))
}

#[cfg(test)]
mod tests {
    use super::{apply_replace_edits, render_public_card, ReplaceEdit, ReplaceRule};

    #[test]
    fn replace_edits_apply_in_order_and_unmatched_edits_refuse() {
        let row = ReplaceRule {
            path: "out".to_owned(),
            from: "in".to_owned(),
            why: "test".to_owned(),
            edits: vec![
                ReplaceEdit { find: "alpha-next".to_owned(), replace: "ops-next".to_owned(), count: Some(1) },
                ReplaceEdit { find: "alpha".to_owned(), replace: "ops".to_owned(), count: Some(1) },
            ],
        };
        assert_eq!(apply_replace_edits(&row, b"alpha-next alpha", 16).unwrap(), b"ops-next ops");
        let missing = ReplaceRule { edits: vec![ReplaceEdit { find: "absent".to_owned(), replace: "x".to_owned(), count: None }], ..row };
        assert_eq!(apply_replace_edits(&missing, b"ops-next ops", 16).unwrap_err(), "replace edit 1 matches nothing");
    }

    #[test]
    fn replace_edits_preserve_filenames_and_compound_identifiers() {
        // The route filename contains the example name. Test both cases so case sensitivity
        // cannot hide an accidental replacement in a constant or a longer identifier.
        let file = "bodies.py";
        let name = &file[1..5];
        let upper = name.to_ascii_uppercase();
        let row = ReplaceRule {
            path: "source".into(), from: "source".into(), why: "test".into(),
            edits: [name, &upper].into_iter().map(|s| ReplaceEdit {
                find: s.into(), replace: "node".into(), count: Some(1),
            }).collect(),
        };
        let input = format!("{file} {name} {upper}_X {upper} pre_{name} {name}2 é{name} {name}λ");
        let expected = format!("{file} node {upper}_X node pre_{name} {name}2 é{name} {name}λ");
        assert_eq!(apply_replace_edits(&row, input.as_bytes(), 256).unwrap(), expected.as_bytes());
    }

    #[test]
    fn replace_edits_bound_each_intermediate_and_refuse_unchanged_output() {
        let mut row = ReplaceRule {
            path: "source".into(), from: "source".into(), why: "test".into(),
            edits: vec![
                ReplaceEdit { find: "a".into(), replace: "bb".into(), count: Some(2) },
                ReplaceEdit { find: "bb".into(), replace: "a".into(), count: Some(2) },
            ],
        };
        assert!(apply_replace_edits(&row, b"a a", 4).unwrap_err().contains("size limit"));
        assert!(apply_replace_edits(&row, b"a a", 5).unwrap_err().contains("unchanged"));
        row.edits.truncate(1);
        assert_eq!(apply_replace_edits(&row, b"a a", 5).unwrap(), b"bb bb");
        assert!(apply_replace_edits(&row, b"aa", 5).unwrap_err().contains("matches nothing"));
        row.edits[0].count = Some(4096);
        row.edits[0].replace = "b".repeat(4096);
        assert!(apply_replace_edits(&row, &b"a ".repeat(4096), usize::MAX).unwrap_err().contains("size limit"));
    }

    #[test]
    fn render_public_card_handles_non_ascii_and_short_sources() {
        let non_ascii = render_public_card("0123456789a\u{00e9}bc", "2026-01-01T00:00:00Z", 3, 1, None);
        assert!(non_ascii.contains("`0123456789a\u{00e9}`"), "unexpected card: {non_ascii}");
        assert!(
            non_ascii.contains("Composed pull: deliberately unnamed (this public copy is a standalone single-tree export with no external composition)."),
            "unnamed pull should explicitly say deliberately unnamed: {non_ascii}"
        );
        assert!(!non_ascii.contains("Composed pull: not named"), "legacy ambiguous wording remains: {non_ascii}");
        let blank = render_public_card("0123456789abcdef0123456789abcdef01234567", "2026-01-01T00:00:00Z", 3, 1, Some("   "));
        assert!(
            blank.contains("Composed pull: deliberately unnamed (this public copy is a standalone single-tree export with no external composition)."),
            "blank pull label should normalize to deliberately unnamed: {blank}"
        );
        let full = render_public_card("0123456789abcdef0123456789abcdef01234567", "2026-01-01T00:00:00Z", 3, 1, Some("pull-1"));
        assert!(full.contains("`0123456789ab`"), "unexpected card: {full}");
        assert!(full.contains("Composed pull: pull-1."), "unexpected card: {full}");
        let short = render_public_card("abc", "2026-01-01T00:00:00Z", 0, 0, None);
        assert!(short.contains("`abc`"), "unexpected card: {short}");
    }
}
