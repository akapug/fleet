//! Read-only, stdout-only native shadow-train driver (`fleetd land-door shadow-train`).
//!
//! Reads `$LAND_QUEUE_DIR/tickets/*` or an explicit immutable snapshot (`--ticket-ids` / `--snapshot`)
//! without taking `scripts/land`'s writer flock or mutating any queue, result, journal, git ref,
//! worktree, or origin state. Reports are emitted exclusively to stdout (zero file writes outside
//! the RAII disposable `GIT_OBJECT_DIRECTORY`). Tips already contained in the fixed base are
//! reported in `already_ids` and excluded before either merge stage. Runs batched `git merge-tree`
//! early-conflict classification (`door/merge.rs` + `.gitattributes`), forms a priority-ordered
//! virtual batch up to `--train-max` via pure `git merge-tree --write-tree`, and optionally
//! integrates with `door/plan.rs::plan_delta`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::DirBuilder;
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use serde_json::{json, Value};

use super::driver::{wait_with_stdin, TreeEntry as DriverTreeEntry};
use super::journal::parse_jsonl;
use super::merge::{
    validate_manifest_pin_field, MergePolicy, MergeRule, DEFAULT_MANIFEST_PIN_FIELD,
};
use super::plan::{
    plan_delta, DoorSettings, PlannedSelectionStatus, SelectionClosure, TreeEntry as PlanTreeEntry,
};
use super::state::DoorState;

const DEFAULT_BASE: &str = "origin/main";
const DEFAULT_TRAIN_MAX: usize = 6;
const DEFAULT_MAX_TIPS: usize = 100;
const DIGEST_DOMAIN: &str = "fleetd-gates:land-door:selection-digest:v1";
const SELECTION_ENV: [&str; 8] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX",
];
static SCRATCH_ODB_SEQ: AtomicU64 = AtomicU64::new(0);

struct ShadowArgs {
    repo: PathBuf,
    queue_dir: Option<PathBuf>,
    base: String,
    base_explicit: bool,
    train_max: usize,
    train_max_explicit: bool,
    max_tips: usize,
    dest_filter: Option<String>,
    ticket_ids: Vec<String>,
    snapshot_path: Option<PathBuf>,
    journal: Option<PathBuf>,
    settings_path: Option<PathBuf>,
    gate_env_digest: String,
    manifest_commit_pin: Option<String>,
    selections: Vec<(String, Vec<String>)>,
    toolchain_paths: Vec<String>,
    modeled_paths: BTreeSet<String>,
    now_s: u64,
    strict_parity: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PregateStamp {
    pub(crate) word: String,
    pub(crate) base: Option<String>,
    pub(crate) gate: Option<String>,
}

#[derive(Clone, Debug)]
struct QueueTicket {
    ticket_id: String,
    tip: String,
    is_p0: bool,
    seat: Option<String>,
    /// The lane the ticket's tip was queued from (scripts/land writes `lane <branch>`), when it names one.
    lane: Option<String>,
    dest: Option<String>,
    enqueued_ns: u128,
    pregate: Option<PregateStamp>,
    /// The last word the ticket's own file carries: the last `pregate <word>` or `restacked <word>` line's word
    /// (scripts/land write_back), with the base=/gate= fields dropped. None when the file has no such line yet.
    last_word: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct PathAttrs {
    land_append: bool,
    jsonl_keyed: bool,
    land_regen: bool,
}

#[derive(Clone, Debug)]
struct MergeTreeRecord {
    clean: bool,
    tree_oid: String,
    conflict_paths: Vec<String>,
}

struct PathKindInfo {
    auto_resolvable: bool,
    class: String,
    kind: &'static str,
    shell_supported: bool,
    door_supported: bool,
}

struct ClassifiedPaths {
    real_paths: Vec<String>,
    auto_resolvable_paths: Vec<String>,
    path_classes: BTreeMap<String, String>,
    divergent_or_unsupported: BTreeMap<String, Value>,
}

struct SnapshotLoad {
    snapshot_mode: &'static str,
    tickets_frozen: bool,
    base_spec: String,
    train_max: usize,
    tickets: Vec<QueueTicket>,
    missing_ticket_ids: Vec<String>,
}

struct GitOut {
    code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn usage_err(msg: impl Into<String>) -> (i32, String) { (2, msg.into()) }
fn runtime_err(msg: impl Into<String>) -> (i32, String) { (1, msg.into()) }

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, (i32, String)> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| usage_err(format!("shadow-train: missing value for {flag}")))
}

fn parse_usize_pos(raw: &str, flag: &str) -> Result<usize, (i32, String)> {
    match raw.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(usage_err(format!("shadow-train: {flag} must be a positive integer, got {raw:?}"))),
    }
}

fn now_unix_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn parse_args(args: &[String]) -> Result<ShadowArgs, (i32, String)> {
    let mut cfg = ShadowArgs {
        repo: PathBuf::from("."),
        queue_dir: std::env::var_os("LAND_QUEUE_DIR").filter(|v| !v.is_empty()).map(PathBuf::from),
        base: DEFAULT_BASE.to_owned(),
        base_explicit: false,
        train_max: DEFAULT_TRAIN_MAX,
        train_max_explicit: false,
        max_tips: DEFAULT_MAX_TIPS,
        dest_filter: None,
        ticket_ids: Vec::new(),
        snapshot_path: None,
        journal: None,
        settings_path: None,
        gate_env_digest: "shadow".to_owned(),
        manifest_commit_pin: None,
        selections: Vec::new(),
        toolchain_paths: Vec::new(),
        modeled_paths: BTreeSet::new(),
        now_s: now_unix_s(),
        strict_parity: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => cfg.repo = PathBuf::from(next_val(args, &mut i, "--repo")?),
            "--queue-dir" => cfg.queue_dir = Some(PathBuf::from(next_val(args, &mut i, "--queue-dir")?)),
            "--base" => { cfg.base = next_val(args, &mut i, "--base")?.to_owned(); cfg.base_explicit = true; }
            "--train-max" => {
                cfg.train_max = parse_usize_pos(next_val(args, &mut i, "--train-max")?, "--train-max")?;
                cfg.train_max_explicit = true;
            }
            "--max-tips" => cfg.max_tips = parse_usize_pos(next_val(args, &mut i, "--max-tips")?, "--max-tips")?,
            "--dest" => cfg.dest_filter = Some(next_val(args, &mut i, "--dest")?.to_owned()),
            "--ticket-ids" => {
                for p in next_val(args, &mut i, "--ticket-ids")?.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    cfg.ticket_ids.push(p.to_owned());
                }
            }
            "--snapshot" => cfg.snapshot_path = Some(PathBuf::from(next_val(args, &mut i, "--snapshot")?)),
            "--journal" => cfg.journal = Some(PathBuf::from(next_val(args, &mut i, "--journal")?)),
            "--settings" => cfg.settings_path = Some(PathBuf::from(next_val(args, &mut i, "--settings")?)),
            "--gate-env-digest" => cfg.gate_env_digest = next_val(args, &mut i, "--gate-env-digest")?.to_owned(),
            "--manifest-commit-pin" | "--prior-commit-pin" => {
                let flag = args[i].as_str();
                cfg.manifest_commit_pin = Some(next_val(args, &mut i, flag)?.to_owned());
            }
            "--selection" => {
                let spec = next_val(args, &mut i, "--selection")?;
                let (id, csv) = spec.split_once(':').ok_or_else(|| {
                    usage_err(format!("shadow-train: --selection must be <id>:<p1,p2>, got {spec:?}"))
                })?;
                let paths = csv.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned).collect();
                cfg.selections.push((id.to_owned(), paths));
            }
            "--toolchain-path" => cfg.toolchain_paths.push(next_val(args, &mut i, "--toolchain-path")?.to_owned()),
            "--modeled-path" => { cfg.modeled_paths.insert(next_val(args, &mut i, "--modeled-path")?.to_owned()); }
            "--now" => {
                let raw = next_val(args, &mut i, "--now")?;
                cfg.now_s = raw.parse::<u64>().map_err(|_| usage_err(format!("shadow-train: invalid --now: {raw:?}")))?;
            }
            "--strict-parity" => cfg.strict_parity = true,
            other => return Err(usage_err(format!("shadow-train: unknown arg {other:?}"))),
        }
        i += 1;
    }
    if cfg.queue_dir.is_none() && cfg.snapshot_path.is_none() {
        return Err(usage_err("shadow-train: --queue-dir (or LAND_QUEUE_DIR) or --snapshot is required"));
    }
    Ok(cfg)
}

fn is_git_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
}

fn is_sha1_40(s: &str) -> bool {
    s.len() == 40
        && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && !s.bytes().all(|b| b == b'0')
}

struct ScratchGitEnv {
    repo: PathBuf,
    temp_objects: PathBuf,
    alternates_env: String,
}

impl Drop for ScratchGitEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_objects);
    }
}

fn unquote_alt_line(line: &str) -> String {
    if line.len() >= 2 && line.starts_with('"') && line.ends_with('"') {
        let inner = &line[1..line.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    out.push(esc);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        line.to_owned()
    }
}

fn parse_alternates_file(target_objects: &Path) -> Result<Vec<PathBuf>, String> {
    let alt_file = target_objects.join("info").join("alternates");
    let Some(raw) = read_optional_utf8(&alt_file)? else {
        return Ok(Vec::new());
    };
    let mut dirs = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parsed = unquote_alt_line(trimmed);
        let p = PathBuf::from(&parsed);
        let resolved = if p.is_absolute() { p } else { target_objects.join(p) };
        dirs.push(resolved);
    }
    Ok(dirs)
}

fn format_git_alternates(dirs: &[PathBuf]) -> String {
    let mut parts = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let s = dir.to_string_lossy();
        if s.contains(':') || s.contains('"') || s.contains('\\') {
            let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
            parts.push(format!("\"{escaped}\""));
        } else {
            parts.push(s.into_owned());
        }
    }
    parts.join(":")
}

fn create_scratch_objects_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = SCRATCH_ODB_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let path = base.join(format!("fleet-shadow-odb-{pid}-{nanos}-{seq}"));
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("failed creating scratch git object dir {}: {e}", path.display())),
        }
    }
    Err("failed creating unique scratch git object dir after 32 attempts".to_owned())
}

fn run_git_raw(
    repo: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    odb: Option<(&Path, &str)>,
) -> Result<GitOut, String> {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .arg("-C").arg(repo).args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for name in SELECTION_ENV { cmd.env_remove(name); }
    if let Some((temp_objects, alternates_env)) = odb {
        cmd.env("GIT_OBJECT_DIRECTORY", temp_objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates_env);
    }
    cmd.stdin(if stdin_bytes.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|e| format!("failed spawning git {:?}: {e}", args))?;
    let output = wait_with_stdin(
        child,
        stdin_bytes,
        &format!("failed writing git stdin {:?}", args),
        &format!("failed waiting on git {:?}", args),
    )?;
    Ok(GitOut {
        code: output.status.code().unwrap_or(-1),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

impl ScratchGitEnv {
    fn new(repo: &Path) -> Result<Self, String> {
        let out = run_git_raw(repo, &["rev-parse", "--git-common-dir"], None, None)?;
        if out.code != 0 {
            return Err(format!("git rev-parse --git-common-dir failed: {}", out.stderr));
        }
        let raw_common = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if raw_common.is_empty() {
            return Err("git rev-parse --git-common-dir returned empty path".to_owned());
        }
        let raw_path = PathBuf::from(&raw_common);
        let joined = if raw_path.is_absolute() { raw_path } else { repo.join(raw_path) };
        let common_dir = std::fs::canonicalize(&joined)
            .map_err(|e| format!("failed canonicalizing git common dir {}: {e}", joined.display()))?;
        let target_objects = common_dir.join("objects");
        if !target_objects.is_dir() {
            return Err(format!("target git object dir missing: {}", target_objects.display()));
        }
        let mut alternates = vec![target_objects.clone()];
        for extra in parse_alternates_file(&target_objects)? {
            if !alternates.contains(&extra) {
                alternates.push(extra);
            }
        }
        let alternates_env = format_git_alternates(&alternates);
        let temp_objects = create_scratch_objects_dir()?;
        Ok(Self { repo: repo.to_path_buf(), temp_objects, alternates_env })
    }

    fn run_git(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Result<GitOut, String> {
        run_git_raw(&self.repo, args, stdin_bytes, Some((&self.temp_objects, &self.alternates_env)))
    }
}

fn rev_parse_verify(git: &ScratchGitEnv, spec: &str) -> Result<String, String> {
    if spec.is_empty() || spec.starts_with('-') {
        return Err(format!("invalid git revision spec: {spec:?}"));
    }
    let out = git.run_git(&["rev-parse", "--verify", "--quiet", spec], None)?;
    if out.code != 0 {
        return Err(format!("git rev-parse --verify {spec} failed: {}", out.stderr));
    }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !is_git_oid(&oid) {
        return Err(format!("rev-parse {spec} returned non-oid {oid:?}"));
    }
    Ok(oid)
}

fn read_optional_utf8(path: &Path) -> Result<Option<String>, String> {
    match read_regular(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("{} is not valid UTF-8: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("failed reading {}: {e}", path.display())),
    }
}

fn is_safe_ticket_id(id: &str) -> bool {
    !id.is_empty() && !id.starts_with('.') && !id.contains('/') && !id.contains('\\') && !id.contains('\0') && id != ".."
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let idx = match (line.find('='), line.find(char::is_whitespace)) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let (k, rest) = line.split_at(idx);
    Some((k.trim(), rest[1..].trim()))
}

pub(crate) fn parse_pregate_value(raw: &str) -> Option<PregateStamp> {
    let (mut words, mut base, mut gate) = (Vec::new(), None, None);
    for tok in raw.split_whitespace() {
        if let Some(b) = tok.strip_prefix("base=").filter(|s| !s.is_empty()) {
            base = Some(b.to_owned());
        } else if let Some(g) = tok.strip_prefix("gate=").filter(|s| !s.is_empty()) {
            gate = Some(g.to_owned());
        } else {
            words.push(tok);
        }
    }
    (!words.is_empty()).then(|| PregateStamp { word: words.join(" "), base, gate })
}

fn is_safe_tip(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && !s.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn parse_ticket_content(ticket_id: String, content: &str, mtime_ns: u128) -> Option<QueueTicket> {
    let (mut tip, mut is_p0, mut seat, mut lane, mut dest) = (String::new(), false, None, None, None);
    let (mut enqueued_ns, mut pregate, mut last_word) = (mtime_ns, None, None);
    for line in content.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some((key, val)) = split_kv(line) else { continue };
        match key {
            "tip" if is_safe_tip(val) => tip = val.to_owned(),
            "priority" => is_p0 = val.eq_ignore_ascii_case("p0"),
            "seat" if !val.is_empty() => seat = Some(val.to_owned()),
            "lane" if !val.is_empty() => lane = Some(val.to_owned()),
            "dest" if !val.is_empty() => dest = Some(val.to_owned()),
            "enqueued_ns" => if let Ok(n) = val.parse::<u128>() { enqueued_ns = n; },
            "pregate" => {
                if let Some(s) = parse_pregate_value(val) {
                    last_word = Some(s.word.clone());
                    pregate = Some(s);
                }
            }
            "restacked" => {
                // scripts/land `write_back <id> green restacked`: "restacked green base=... gate=..." (a green that
                // answered a restack). Its word reads the same way, and it is the ticket's latest word.
                if let Some(s) = parse_pregate_value(val) {
                    last_word = Some(format!("restacked {}", s.word));
                }
            }
            _ => {}
        }
    }
    (!tip.is_empty()).then_some(QueueTicket { ticket_id, tip, is_p0, seat, lane, dest, enqueued_ns, pregate, last_word })
}

fn check_tickets_dir(tickets_dir: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(tickets_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => Ok(true),
        Ok(_) => Err(format!("refusing symlink or non-directory tickets dir {}", tickets_dir.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("failed inspecting tickets dir {}: {e}", tickets_dir.display())),
    }
}

fn read_one_ticket_file(tickets_dir: &Path, ticket_id: &str) -> Result<Option<QueueTicket>, String> {
    if !is_safe_ticket_id(ticket_id) {
        return Err(format!("invalid ticket id {ticket_id:?}"));
    }
    read_ticket_path(tickets_dir.join(ticket_id), ticket_id)
}

fn read_ticket_path(path: PathBuf, ticket_id: &str) -> Result<Option<QueueTicket>, String> {
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("failed stat on ticket {}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink ticket {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("refusing non-regular ticket {}", path.display()));
    }
    let mtime_ns = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("refusing unreadable or symlink ticket {}: {e}", path.display())),
    };
    let text = String::from_utf8(bytes).map_err(|e| format!("ticket {} is not valid UTF-8: {e}", path.display()))?;
    Ok(parse_ticket_content(ticket_id.to_owned(), &text, mtime_ns))
}

fn read_explicit_ticket_ids(queue_dir: &Path, ordered_ids: &[String]) -> Result<(Vec<QueueTicket>, Vec<String>), String> {
    let tickets_dir = queue_dir.join("tickets");
    if !check_tickets_dir(&tickets_dir)? {
        return Ok((Vec::new(), ordered_ids.to_vec()));
    }
    let (mut tickets, mut missing, mut seen) = (Vec::new(), Vec::new(), BTreeSet::new());
    for id in ordered_ids {
        if !seen.insert(id.as_str()) { continue; }
        match read_one_ticket_file(&tickets_dir, id)? {
            Some(t) => tickets.push(t),
            None => missing.push(id.clone()),
        }
    }
    Ok((tickets, missing))
}

/// One ticket waiting in the land queue (in `tickets/`, no `results/` row yet), as a reader outside the door needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTicket {
    pub ticket_id: String,
    pub tip: String,
    pub seat: Option<String>,
    pub lane: Option<String>,
    pub enqueued_ns: u128,
    /// Historical only: the last parsed pre-gate says green, not necessarily reusable on today's base.
    pub recorded_pregate_green: bool,
    /// The last word the ticket file itself carries (its latest `pregate <word>` or `restacked <word>` line), None when
    /// no such line is written yet.
    pub last_word: Option<String>,
    /// The stage the ticket's last stamp (`stamps/<id>`, scripts/land `stamp()`) puts it in, named as land-flow names
    /// it (queue, pregate, compose, train, push), and that stamp's epoch in ns; None when the ticket has no stamp.
    pub stage: Option<String>,
    pub since_ns: Option<u128>,
}

/// The stage a ticket's last stamp word (`stamps/<id>`, scripts/land `stamp()`) names, as land-flow names it. A word
/// this reader does not know is reported as itself, never misfiled under another stage.
fn stage_of_stamp(what: &str) -> String {
    match what {
        "queued" => "queue".to_owned(),
        "pregate_filed" | "pregate_selected" | "pregate_start" => "pregate".to_owned(),
        "pregate_end" => "compose".to_owned(),
        "train_start" | "regen_commit" => "train".to_owned(),
        "train_end" => "push".to_owned(),
        other => other.to_owned(),
    }
}

/// (stage, since_ns) from the ticket's own clock file `stamps/<id>`: its last "<what> <epoch> [job]" line.
fn ticket_stage(queue_dir: &Path, ticket_id: &str) -> (Option<String>, Option<u128>) {
    let path = queue_dir.join("stamps").join(ticket_id);
    let Ok(bytes) = read_regular(&path) else { return (None, None) };
    let text = String::from_utf8_lossy(&bytes);
    let Some(last) = text.lines().rev().find(|l| !l.trim().is_empty()) else { return (None, None) };
    let mut parts = last.split_whitespace();
    let Some(what) = parts.next() else { return (None, None) };
    let since = parts.next().and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v > 0.0)
        .map(|s| (s * 1e9) as u128);
    (Some(stage_of_stamp(what)), since)
}

/// The queue's waiting tickets, read by the door's own ticket reader ([`read_queue_tickets`], every destination): the
/// refocus owed line (fleetd-hooks facts/owed_by.rs) reads a red lane requeued after its red as owing nothing.
pub fn pending_tickets(queue_dir: &Path) -> Result<Vec<PendingTicket>, String> {
    Ok(read_queue_tickets(queue_dir, None)?
        .into_iter()
        .map(|t| {
            let (stage, since_ns) = ticket_stage(queue_dir, &t.ticket_id);
            PendingTicket {
                ticket_id: t.ticket_id, tip: t.tip, seat: t.seat, lane: t.lane, enqueued_ns: t.enqueued_ns,
                recorded_pregate_green: t.pregate.is_some_and(|stamp| stamp.word.split_whitespace().next() == Some("green")),
                last_word: t.last_word,
                stage,
                since_ns,
            }
        })
        .collect())
}

fn read_queue_tickets(queue_dir: &Path, dest_filter: Option<&str>) -> Result<Vec<QueueTicket>, String> {
    queue_entries(queue_dir, dest_filter, false)
}

/// Only withdrawal needs to see an unpublished `.id`: it can name it, but the door cannot yet withdraw it.
/// Keep the dot until the caller distinguishes those two cases. Never offer a dot file to the train.
pub(in crate::land) fn withdrawal_matches(queue_dir: &Path, tip: &str) -> Result<Vec<String>, String> {
    Ok(queue_entries(queue_dir, None, true)?.into_iter()
        .filter(|t| crate::land::git::is_oid(&t.tip) && t.tip.starts_with(tip))
        .map(|t| t.ticket_id).collect())
}

fn queue_entries(queue_dir: &Path, dest_filter: Option<&str>, include_preflight: bool) -> Result<Vec<QueueTicket>, String> {
    let (tickets_dir, results_dir) = (queue_dir.join("tickets"), queue_dir.join("results"));
    if !check_tickets_dir(&tickets_dir)? {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for ent in std::fs::read_dir(&tickets_dir).map_err(|e| format!("failed reading {}: {e}", tickets_dir.display()))? {
        let ent = ent.map_err(|e| format!("failed reading dir entry in {}: {e}", tickets_dir.display()))?;
        let name = ent.file_name().to_string_lossy().into_owned();
        if include_preflight || !name.starts_with('.') { names.push(name); }
    }
    names.sort();
    let mut tickets = Vec::new();
    for name in names {
        // Preflight and published tickets share one result key. Only the ticket file can have a dot.
        let (ticket_id, preflight) = match name.strip_prefix('.') {
            Some(id) => (id.to_owned(), Some(name)),
            None => (name, None),
        };
        // scripts/land valid_ticket_id, including for the command shown for a preflight ticket.
        if include_preflight && (!ticket_id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || !ticket_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))) { continue; }
        match std::fs::symlink_metadata(results_dir.join(&ticket_id)) {
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("failed inspecting result for {ticket_id}: {e}")),
        }
        let ticket = if let Some(hidden) = preflight {
            read_ticket_path(tickets_dir.join(&hidden), &hidden)?
        } else {
            read_one_ticket_file(&tickets_dir, &ticket_id)?
        };
        let Some(ticket) = ticket else { continue };
        if dest_filter.is_none_or(|want| ticket.dest.as_deref() == Some(want)) {
            tickets.push(ticket);
        }
    }
    tickets.sort_by(|a, b| (!a.is_p0).cmp(&!b.is_p0).then_with(|| a.ticket_id.cmp(&b.ticket_id)));
    Ok(tickets)
}

fn parse_snapshot_ticket(idx: usize, item: &Value) -> Result<QueueTicket, String> {
    let m = item.as_object().ok_or_else(|| format!("snapshot tickets[{idx}] must be an object"))?;
    let tid = m.get("ticket_id").and_then(Value::as_str).filter(|s| is_safe_ticket_id(s))
        .ok_or_else(|| format!("snapshot tickets[{idx}] invalid or missing ticket_id"))?.to_owned();
    let tip = m.get("tip").and_then(Value::as_str).filter(|s| is_safe_tip(s))
        .ok_or_else(|| format!("snapshot tickets[{idx}] invalid or missing tip"))?.to_owned();
    let is_p0 = m.get("priority").and_then(Value::as_str).is_some_and(|p| p.eq_ignore_ascii_case("p0"));
    let seat = m.get("seat").and_then(Value::as_str).map(str::to_owned);
    let lane = m.get("lane").and_then(Value::as_str).map(str::to_owned);
    let dest = m.get("dest").and_then(Value::as_str).map(str::to_owned);
    let enqueued_ns = m.get("enqueued_ns")
        .and_then(|v| v.as_u64().map(u128::from).or_else(|| v.as_str().and_then(|s| s.parse::<u128>().ok())))
        .unwrap_or(0);
    let pregate = m.get("pregate").and_then(Value::as_str).and_then(parse_pregate_value);
    let last_word = pregate.as_ref().map(|s| s.word.clone());
    Ok(QueueTicket { ticket_id: tid, tip, is_p0, seat, lane, dest, enqueued_ns, pregate, last_word })
}

fn load_tickets_for_run(cfg: &ShadowArgs) -> Result<SnapshotLoad, String> {
    if let Some(snap_path) = cfg.snapshot_path.as_deref() {
        let raw_bytes = read_regular(snap_path)
            .map_err(|e| format!("failed reading snapshot {}: {e}", snap_path.display()))?;
        let raw = String::from_utf8(raw_bytes)
            .map_err(|e| format!("snapshot {} is not valid UTF-8: {e}", snap_path.display()))?;
        let doc: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("snapshot {} invalid JSON: {e}", snap_path.display()))?;
        let obj = doc.as_object().ok_or_else(|| format!("snapshot {} root must be a JSON object", snap_path.display()))?;
        let base_spec = match obj.get("base").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            Some(sb) => {
                if cfg.base_explicit && cfg.base != sb {
                    return Err(format!("snapshot base {sb:?} disagrees with explicit --base {:?}", cfg.base));
                }
                sb.to_owned()
            }
            None => cfg.base.clone(),
        };
        let train_max = if cfg.train_max_explicit {
            cfg.train_max
        } else {
            obj.get("train_max").and_then(Value::as_u64).map(|n| n.max(1) as usize).unwrap_or(cfg.train_max)
        };
        if let Some(arr) = obj.get("tickets").and_then(Value::as_array) {
            let tickets = arr.iter().enumerate().map(|(i, v)| parse_snapshot_ticket(i, v)).collect::<Result<Vec<_>, _>>()?;
            return Ok(SnapshotLoad { snapshot_mode: "snapshot", tickets_frozen: true, base_spec, train_max, tickets, missing_ticket_ids: Vec::new() });
        }
        let ids: Vec<String> = obj.get("ticket_ids").and_then(Value::as_array)
            .ok_or_else(|| format!("snapshot {} must contain 'tickets' or 'ticket_ids'", snap_path.display()))?
            .iter().filter_map(Value::as_str).map(str::to_owned).collect();
        let q = cfg.queue_dir.as_deref().ok_or_else(|| "snapshot with ticket_ids requires --queue-dir".to_owned())?;
        let (tickets, missing_ticket_ids) = read_explicit_ticket_ids(q, &ids)?;
        return Ok(SnapshotLoad { snapshot_mode: "snapshot", tickets_frozen: false, base_spec, train_max, tickets, missing_ticket_ids });
    }
    let q = cfg.queue_dir.as_deref().ok_or_else(|| "--queue-dir (or LAND_QUEUE_DIR) is required".to_owned())?;
    if !cfg.ticket_ids.is_empty() {
        let (tickets, missing_ticket_ids) = read_explicit_ticket_ids(q, &cfg.ticket_ids)?;
        return Ok(SnapshotLoad { snapshot_mode: "ticket_ids", tickets_frozen: false, base_spec: cfg.base.clone(), train_max: cfg.train_max, tickets, missing_ticket_ids });
    }
    Ok(SnapshotLoad {
        snapshot_mode: "live_queue",
        tickets_frozen: false,
        base_spec: cfg.base.clone(),
        train_max: cfg.train_max,
        tickets: read_queue_tickets(q, cfg.dest_filter.as_deref())?,
        missing_ticket_ids: Vec::new(),
    })
}

fn check_commits_present(git: &ScratchGitEnv, tips: &[&str]) -> Result<Vec<bool>, String> {
    if tips.is_empty() { return Ok(Vec::new()); }
    let mut stdin = Vec::with_capacity(tips.len() * 42);
    for tip in tips { stdin.extend_from_slice(tip.as_bytes()); stdin.push(b'\n'); }
    let out = git.run_git(&["cat-file", "--batch-check=%(objecttype)"], Some(&stdin))?;
    if out.code != 0 { return Err(format!("git cat-file --batch-check failed: {}", out.stderr)); }
    let present: Vec<bool> = String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim() == "commit").collect();
    if present.len() != tips.len() {
        return Err(format!("git cat-file returned {} lines for {} tips", present.len(), tips.len()));
    }
    Ok(present)
}

fn parse_merge_tree_stdin_z(bytes: &[u8], expected: usize) -> Result<Vec<MergeTreeRecord>, String> {
    let mut parts = bytes.split(|&b| b == 0);
    let mut records = Vec::with_capacity(expected);
    for idx in 0..expected {
        let status = std::str::from_utf8(parts.next().ok_or_else(|| format!("merge-tree truncated at {idx} status"))?)
            .map_err(|_| format!("merge-tree record {idx} non-UTF-8 status"))?;
        let clean = match status {
            "1" => true,
            "0" => false,
            other => return Err(format!("merge-tree record {idx} unexpected status {other:?}")),
        };
        let tree_oid = std::str::from_utf8(parts.next().ok_or_else(|| format!("merge-tree truncated at {idx} tree"))?)
            .map_err(|_| format!("merge-tree record {idx} non-UTF-8 tree"))?.to_owned();
        if !is_git_oid(&tree_oid) { return Err(format!("merge-tree record {idx} invalid tree oid {tree_oid:?}")); }
        let mut conflict_paths = Vec::new();
        for tok in parts.by_ref() {
            if tok.is_empty() { break; }
            let path = std::str::from_utf8(tok).map_err(|_| format!("merge-tree record {idx} non-UTF-8 path"))?.to_owned();
            if !conflict_paths.contains(&path) { conflict_paths.push(path); }
        }
        conflict_paths.sort();
        records.push(MergeTreeRecord { clean, tree_oid, conflict_paths });
    }
    Ok(records)
}

fn batch_merge_tree(git: &ScratchGitEnv, base: &str, tips: &[&str]) -> Result<Vec<MergeTreeRecord>, String> {
    if tips.is_empty() { return Ok(Vec::new()); }
    let mut stdin = Vec::with_capacity(tips.len() * 84);
    for tip in tips {
        stdin.extend_from_slice(base.as_bytes());
        stdin.push(b' ');
        stdin.extend_from_slice(tip.as_bytes());
        stdin.push(b'\n');
    }
    let attr_arg = format!("--attr-source={base}");
    let out = git.run_git(&[&attr_arg, "merge-tree", "--write-tree", "--name-only", "--no-messages", "--stdin", "-z"], Some(&stdin))?;
    if out.code != 0 { return Err(format!("git merge-tree --stdin failed: {}", out.stderr)); }
    parse_merge_tree_stdin_z(&out.stdout, tips.len())
}

fn batch_check_attrs(git: &ScratchGitEnv, base: &str, paths: &[String], cache: &mut BTreeMap<String, PathAttrs>) -> Result<(), String> {
    let missing: Vec<&str> = paths.iter().map(String::as_str).filter(|p| !cache.contains_key(*p)).collect();
    if missing.is_empty() { return Ok(()); }
    let mut stdin = Vec::new();
    for p in &missing { stdin.extend_from_slice(p.as_bytes()); stdin.push(0); }
    let attr_arg = format!("--attr-source={base}");
    let out = git.run_git(&[&attr_arg, "check-attr", "--stdin", "-z", "land-append", "merge", "jsonl-key", "land-regen"], Some(&stdin))?;
    if out.code != 0 { return Err(format!("git check-attr failed: {}", out.stderr)); }
    let tokens: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut idx = 0;
    while idx + 2 < tokens.len() {
        let path = std::str::from_utf8(tokens[idx]).map_err(|_| "git check-attr non-UTF-8 path".to_owned())?;
        if path.is_empty() { break; }
        let attr = std::str::from_utf8(tokens[idx + 1]).map_err(|_| "git check-attr non-UTF-8 attr".to_owned())?;
        let val = std::str::from_utf8(tokens[idx + 2]).map_err(|_| "git check-attr non-UTF-8 value".to_owned())?;
        let entry = cache.entry(path.to_owned()).or_default();
        match attr {
            "land-append" if val == "set" => entry.land_append = true,
            "merge" if val == "jsonl-keyed" => entry.jsonl_keyed = true,
            "jsonl-key" if val != "unspecified" && val != "unset" => entry.jsonl_keyed = true,
            "land-regen" if val == "set" => entry.land_regen = true,
            _ => {}
        }
        idx += 3;
    }
    for p in missing { cache.entry(p.to_owned()).or_default(); }
    Ok(())
}

fn is_shipped_fleet_json(path: &str) -> bool {
    path == "shipped_fleet.json" || path.ends_with("/shipped_fleet.json")
}

fn is_suite_rs(path: &str) -> bool {
    let fname = path.rsplit('/').next().unwrap_or(path);
    fname.starts_with("suite") && fname.ends_with(".rs")
}

fn classify_path(path: &str, policy: &MergePolicy, attrs: &BTreeMap<String, PathAttrs>) -> PathKindInfo {
    let attr_class = attrs.get(path).and_then(|a| {
        if a.land_append { Some(("attr:land-append", false)) }
        else if a.jsonl_keyed { Some(("attr:jsonl-keyed", false)) }
        else if a.land_regen { Some(("attr:land-regen", true)) }
        else { None }
    });
    let door_class = policy.rule_for(path).map(|rule| match rule {
        MergeRule::AppendOnly => "door:append_only",
        MergeRule::KeyedJsonl { .. } => "door:keyed_jsonl",
        MergeRule::KeyedJson { .. } => "door:keyed_json",
        MergeRule::ManifestCommitPin { .. } => "door:manifest_commit_pin",
        MergeRule::DutyBudgets { .. } => "door:duty_budgets",
        MergeRule::ModDeclUnion => "door:mod_decl_union",
    });
    match (attr_class, door_class) {
        (Some((aclass, is_regen)), Some(_)) => PathKindInfo {
            auto_resolvable: true, class: aclass.to_owned(),
            kind: if is_regen { "attr_regen_and_door" } else { "both_supported" },
            shell_supported: true, door_supported: true,
        },
        (Some((aclass, is_regen)), None) => PathKindInfo {
            auto_resolvable: true, class: aclass.to_owned(),
            kind: if is_regen { "attr_regen_only" } else { "attr_only" },
            shell_supported: true, door_supported: false,
        },
        (None, Some(dclass)) => PathKindInfo {
            auto_resolvable: true, class: dclass.to_owned(),
            kind: "door_only", shell_supported: false, door_supported: true,
        },
        (None, None) if is_shipped_fleet_json(path) => PathKindInfo {
            auto_resolvable: false, class: "hotspot:shipped_fleet_json".to_owned(),
            kind: "unsupported_hotspot", shell_supported: false, door_supported: false,
        },
        (None, None) if is_suite_rs(path) => PathKindInfo {
            auto_resolvable: false, class: "hotspot:suite_rs".to_owned(),
            kind: "unsupported_hotspot", shell_supported: false, door_supported: false,
        },
        (None, None) => PathKindInfo {
            auto_resolvable: false, class: "real_conflict".to_owned(),
            kind: "unsupported_conflict", shell_supported: false, door_supported: false,
        },
    }
}

fn classify_paths(paths: &[String], policy: &MergePolicy, attrs: &BTreeMap<String, PathAttrs>) -> ClassifiedPaths {
    let (mut real_paths, mut auto_resolvable_paths) = (Vec::new(), Vec::new());
    let (mut path_classes, mut divergent_or_unsupported) = (BTreeMap::new(), BTreeMap::new());
    for p in paths {
        let info = classify_path(p, policy, attrs);
        if info.auto_resolvable { auto_resolvable_paths.push(p.clone()); } else { real_paths.push(p.clone()); }
        if info.kind != "both_supported" {
            divergent_or_unsupported.insert(p.clone(), json!({
                "path": p, "class": info.class, "kind": info.kind,
                "shell_supported": info.shell_supported, "door_supported": info.door_supported,
            }));
        }
        path_classes.insert(p.clone(), info.class);
    }
    ClassifiedPaths { real_paths, auto_resolvable_paths, path_classes, divergent_or_unsupported }
}

fn find_merge_base(git: &ScratchGitEnv, base: &str, batch_tips: &[String], tip: &str) -> Result<Option<String>, String> {
    for prev in batch_tips.iter().rev() {
        if git.run_git(&["merge-base", "--is-ancestor", "--end-of-options", prev, tip], None)?.code == 0 {
            return Ok(Some(prev.clone()));
        }
    }
    let out = git.run_git(&["merge-base", "--end-of-options", base, tip], None)?;
    if out.code == 1 { return Ok(None); }
    if out.code != 0 { return Err(format!("git merge-base {base} {tip} failed: {}", out.stderr)); }
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if !is_git_oid(&oid) { return Err(format!("git merge-base returned invalid oid {oid:?}")); }
    Ok(Some(oid))
}

fn merge_tree_step(git: &ScratchGitEnv, base: &str, merge_base: &str, acc_tree: &str, tip: &str) -> Result<MergeTreeRecord, String> {
    let (attr_arg, mb_arg) = (format!("--attr-source={base}"), format!("--merge-base={merge_base}"));
    let out = git.run_git(&[&attr_arg, "merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", &mb_arg, "--end-of-options", acc_tree, tip], None)?;
    if out.code != 0 && out.code != 1 {
        return Err(format!("git merge-tree step failed (exit {}): {}", out.code, out.stderr));
    }
    let mut parts = out.stdout.split(|&b| b == 0);
    let tree_oid = std::str::from_utf8(parts.next().ok_or_else(|| "git merge-tree step produced empty output".to_owned())?)
        .map_err(|_| "git merge-tree step non-UTF-8 tree oid".to_owned())?.trim().to_owned();
    if !is_git_oid(&tree_oid) { return Err(format!("git merge-tree step returned invalid tree oid {tree_oid:?}")); }
    let mut conflict_paths = Vec::new();
    for tok in parts.filter(|t| !t.is_empty()) {
        let path = std::str::from_utf8(tok).map_err(|_| "git merge-tree step non-UTF-8 conflict path".to_owned())?.to_owned();
        if !conflict_paths.contains(&path) { conflict_paths.push(path); }
    }
    conflict_paths.sort();
    Ok(MergeTreeRecord { clean: out.code == 0, tree_oid, conflict_paths })
}

fn diff_tree_paths(git: &ScratchGitEnv, base_tree: &str, composed_tree: &str) -> Result<Vec<String>, String> {
    let out = git.run_git(&["diff-tree", "-r", "--name-only", "-z", base_tree, composed_tree], None)?;
    if out.code != 0 { return Err(format!("git diff-tree failed: {}", out.stderr)); }
    let mut paths = Vec::new();
    for tok in out.stdout.split(|&b| b == 0).filter(|t| !t.is_empty()) {
        paths.push(std::str::from_utf8(tok).map_err(|_| "git diff-tree non-UTF-8 path".to_owned())?.to_owned());
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn resolve_manifest_pin(git: &ScratchGitEnv, composed_tree: &str, base_sha: &str, explicit: Option<&str>) -> String {
    if let Some(pin) = explicit { return pin.to_owned(); }
    let spec = format!("{composed_tree}:ledger/manifest.json");
    if let Ok(out) = git.run_git(&["show", &spec], None) {
        if out.code == 0 {
            if let Ok(pin) = validate_manifest_pin_field(&String::from_utf8_lossy(&out.stdout), DEFAULT_MANIFEST_PIN_FIELD) {
                return pin;
            }
        }
    }
    base_sha.to_owned()
}

fn load_settings_readonly(explicit: Option<&Path>, now_s: u64) -> Result<DoorSettings, String> {
    if let Some(p) = explicit {
        return match read_optional_utf8(p)? {
            Some(raw) => DoorSettings::from_settings_json_at(&raw, now_s as f64).map_err(|e| format!("settings {}: {e}", p.display())),
            None => Ok(DoorSettings::default()),
        };
    }
    if let Some(home) = fleetd_infra::fabhome::fab_home() {
        let p = home.join("_global").join("settings.json");
        if let Some(raw) = read_optional_utf8(&p)? {
            return DoorSettings::from_settings_json_at(&raw, now_s as f64).map_err(|e| format!("settings {}: {e}", p.display()));
        }
    }
    Ok(DoorSettings::default())
}

fn normalize_tree_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.contains(['\0', '\n', '\r']) {
        return Err(format!("invalid tree path {raw:?}"));
    }
    let mut p = raw.trim_start_matches("./");
    while p.len() > 1 && p.ends_with('/') {
        p = &p[..p.len() - 1];
    }
    if p.is_empty() {
        return Ok(".".to_owned());
    }
    if p.starts_with('/') || p.split('/').any(|seg| seg == "..") {
        return Err(format!("path escapes repository root: {raw:?}"));
    }
    Ok(p.to_owned())
}

fn inspect_tree_entries_in(git: &ScratchGitEnv, commit_or_tree: &str, paths: &[&str]) -> Result<Vec<DriverTreeEntry>, String> {
    if commit_or_tree.is_empty() || commit_or_tree.starts_with('-') {
        return Err(format!("invalid commit_or_tree: {commit_or_tree:?}"));
    }
    let tree_oid = rev_parse_verify(git, &format!("{commit_or_tree}^{{tree}}"))?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let (mut requested, mut seen) = (Vec::with_capacity(paths.len()), HashSet::new());
    for &raw in paths {
        let norm = normalize_tree_path(raw)?;
        if seen.insert(norm.clone()) {
            requested.push(norm);
        }
    }
    requested.sort();
    let mut args: Vec<&str> = Vec::with_capacity(5 + requested.len());
    args.extend(["ls-tree", "-r", "-z", &tree_oid, "--"]);
    for req in &requested {
        args.push(req.as_str());
    }
    let out = git.run_git(&args, None)?;
    if out.code != 0 {
        return Err(format!("git ls-tree failed: {}", out.stderr));
    }
    let mut entries: BTreeMap<String, DriverTreeEntry> = BTreeMap::new();
    for record in out.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let line = std::str::from_utf8(record).map_err(|_| "git ls-tree returned non-UTF-8 path".to_owned())?;
        let (meta, path) = line.split_once('\t').ok_or_else(|| format!("malformed ls-tree line: {line:?}"))?;
        let parts: Vec<&str> = meta.split(' ').collect();
        let [mode, _kind, oid] = parts.as_slice() else {
            return Err(format!("malformed ls-tree metadata: {meta:?}"));
        };
        if !is_git_oid(oid) {
            return Err(format!("invalid ls-tree oid {oid:?} for {path:?}"));
        }
        entries.insert(path.to_owned(), DriverTreeEntry {
            path: path.to_owned(), mode_octal: (*mode).to_owned(), blob_oid: Some((*oid).to_owned()),
        });
    }
    for req in requested {
        let matched = if req == "." {
            !entries.is_empty()
        } else {
            let prefix = format!("{req}/");
            entries.keys().any(|k| k == &req || k.starts_with(prefix.as_str()))
        };
        if !matched {
            entries.insert(req.clone(), DriverTreeEntry {
                path: req, mode_octal: "000000".to_owned(), blob_oid: None,
            });
        }
    }
    Ok(entries.into_values().collect())
}

fn push_len_prefixed(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(value.len().to_string().as_bytes());
    buf.push(b':');
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
}

fn push_driver_entries(buf: &mut Vec<u8>, section: &str, entries: &[DriverTreeEntry]) {
    push_len_prefixed(buf, section);
    push_len_prefixed(buf, &entries.len().to_string());
    for entry in entries {
        push_len_prefixed(buf, &entry.path);
        push_len_prefixed(buf, &entry.mode_octal);
        match &entry.blob_oid {
            Some(oid) => {
                push_len_prefixed(buf, "present");
                push_len_prefixed(buf, oid);
            }
            None => push_len_prefixed(buf, "absent"),
        }
    }
}

fn hash_selection_digest(
    tree_oid: &str,
    selection: &[DriverTreeEntry],
    toolchain: &[DriverTreeEntry],
    gate_env_digest: &str,
    manifest_commit_pin: &str,
) -> Result<String, String> {
    if !is_sha1_40(manifest_commit_pin) {
        return Err(format!("manifest_commit_pin must be a 40-char lowercase hex SHA-1, got {manifest_commit_pin:?}"));
    }
    if !is_git_oid(tree_oid) {
        return Err(format!("tree_oid must be a full git OID, got {tree_oid:?}"));
    }
    let mut payload = Vec::with_capacity(512);
    push_len_prefixed(&mut payload, DIGEST_DOMAIN);
    push_len_prefixed(&mut payload, manifest_commit_pin);
    push_len_prefixed(&mut payload, gate_env_digest);
    push_driver_entries(&mut payload, "selection", selection);
    push_driver_entries(&mut payload, "toolchain", toolchain);
    Ok(sha256_hex(&payload))
}

fn convert_plan_entries(entries: &[DriverTreeEntry]) -> Result<Vec<PlanTreeEntry>, String> {
    entries.iter().map(|e| {
        let mode = u32::from_str_radix(&e.mode_octal, 8).map_err(|err| format!("invalid octal mode {:?}: {err}", e.mode_octal))?;
        Ok(PlanTreeEntry { path: e.path.clone(), mode, blob_oid: e.blob_oid.clone() })
    }).collect()
}

fn compute_shadow_plan_delta(
    cfg: &ShadowArgs,
    git: &ScratchGitEnv,
    journal_path: &Path,
    base_sha: &str,
    base_tree: &str,
    composed_tree: &str,
) -> Result<Value, String> {
    let settings = load_settings_readonly(cfg.settings_path.as_deref(), cfg.now_s)?;
    let (state, truncated) = match read_optional_utf8(journal_path)? {
        Some(raw) => {
            let parsed = parse_jsonl(&raw).map_err(|e| format!("journal {}: {e}", journal_path.display()))?;
            (DoorState::replay(settings, &parsed.events), parsed.truncated_trailing_line.is_some())
        }
        None => (DoorState::new(settings), false),
    };
    let changed_paths = diff_tree_paths(git, base_tree, composed_tree)?;
    let manifest_pin = resolve_manifest_pin(git, composed_tree, base_sha, cfg.manifest_commit_pin.as_deref());
    let default_sel = vec![("train-gate".to_owned(), vec![".".to_owned()])];
    let using_default = cfg.selections.is_empty();
    let specs = if using_default { &default_sel } else { &cfg.selections };
    let modeled_paths: BTreeSet<String> = if cfg.modeled_paths.is_empty() && using_default {
        changed_paths.iter().cloned().collect()
    } else {
        cfg.modeled_paths.clone()
    };
    let tc_refs: Vec<&str> = cfg.toolchain_paths.iter().map(String::as_str).collect();
    let tc_raw = inspect_tree_entries_in(git, composed_tree, &tc_refs)?;
    let tc_entries = convert_plan_entries(&tc_raw)?;
    let (mut closures, mut driver_digests) = (Vec::with_capacity(specs.len()), BTreeMap::new());
    for (sel_id, sel_paths) in specs {
        let sel_refs: Vec<&str> = sel_paths.iter().map(String::as_str).collect();
        let sel_raw = inspect_tree_entries_in(git, composed_tree, &sel_refs)?;
        let drv = hash_selection_digest(composed_tree, &sel_raw, &tc_raw, &cfg.gate_env_digest, &manifest_pin)?;
        driver_digests.insert(sel_id.clone(), drv);
        closures.push(SelectionClosure {
            selection_id: sel_id.clone(),
            entries: convert_plan_entries(&sel_raw)?,
            toolchain_inputs: tc_entries.clone(),
            gate_env_digest: cfg.gate_env_digest.clone(),
            pinned_manifest_commit: Some(manifest_pin.clone()),
        });
    }
    let delta = plan_delta(&closures, &changed_paths, &modeled_paths, &state.kept_verdicts)
        .map_err(|e| format!("plan_delta: {e}"))?;
    let (mut reused, mut needed) = (Vec::new(), Vec::new());
    for sel in delta.selections {
        let drv = driver_digests.get(&sel.selection_id).cloned().unwrap_or_default();
        match sel.status {
            PlannedSelectionStatus::Reused { original_job_id } => reused.push(json!({
                "selection_id": sel.selection_id, "input_digest": sel.input_digest,
                "driver_digest": drv, "gate_env_digest": sel.gate_env_digest, "original_job_id": original_job_id,
            })),
            PlannedSelectionStatus::Needed => needed.push(json!({
                "selection_id": sel.selection_id, "input_digest": sel.input_digest,
                "driver_digest": drv, "gate_env_digest": sel.gate_env_digest,
            })),
        }
    }
    Ok(json!({
        "journal_truncated": truncated, "kept_verdicts_count": state.kept_verdicts.len(),
        "widened_by_unmodelled": delta.widened_by_unmodelled, "reused": reused, "needed": needed,
    }))
}

fn conflict_json(ticket: &QueueTicket, conflict_paths: &[String], c: &ClassifiedPaths) -> Value {
    let pregate_val = ticket.pregate.as_ref().map(|p| json!({"word": p.word, "base": p.base, "gate": p.gate}));
    let divergent: Vec<&Value> = c.divergent_or_unsupported.values().collect();
    json!({
        "ticket_id": ticket.ticket_id, "tip": ticket.tip,
        "priority": if ticket.is_p0 { "p0" } else { "normal" },
        "seat": ticket.seat, "enqueued_ns": ticket.enqueued_ns.to_string(),
        "pregate": pregate_val, "conflict_paths": conflict_paths,
        "real_paths": c.real_paths, "auto_resolvable_paths": c.auto_resolvable_paths,
        "path_classes": c.path_classes, "divergent_or_unsupported_paths": divergent,
    })
}

/// CLI entrypoint wired from `fleetd land-door shadow-train`.
pub fn cli_run(args: &[String], stdout: &mut dyn Write) -> Result<i32, (i32, String)> {
    let cfg = parse_args(args)?;
    let snap = load_tickets_for_run(&cfg).map_err(runtime_err)?;
    let git = ScratchGitEnv::new(&cfg.repo).map_err(runtime_err)?;
    let base_sha = rev_parse_verify(&git, &format!("{}^{{commit}}", snap.base_spec)).map_err(runtime_err)?;
    let base_tree = rev_parse_verify(&git, &format!("{base_sha}^{{tree}}")).map_err(runtime_err)?;

    let queue_depth = snap.tickets.len();
    let p0_depth = snap.tickets.iter().filter(|t| t.is_p0).count();
    let bounded = &snap.tickets[..snap.tickets.len().min(cfg.max_tips)];
    let tip_refs: Vec<&str> = bounded.iter().map(|t| t.tip.as_str()).collect();
    let present_flags = check_commits_present(&git, &tip_refs).map_err(runtime_err)?;

    let (mut missing_tip_ids, mut already_ids, mut pending_tickets) = (Vec::new(), Vec::new(), Vec::new());
    for (ticket, ok) in bounded.iter().zip(present_flags) {
        if !ok {
            missing_tip_ids.push(ticket.ticket_id.clone());
            continue;
        }
        // The shell train skips ancestors of the fixed base, not of the growing batch.
        let ancestor = git.run_git(&["merge-base", "--is-ancestor", "--", &ticket.tip, &base_sha], None)
            .map_err(runtime_err)?;
        match ancestor.code {
            0 => already_ids.push(ticket.ticket_id.clone()),
            1 => pending_tickets.push(ticket),
            code => return Err(runtime_err(format!(
                "git merge-base --is-ancestor for ticket {:?} failed (exit {code}): {}",
                ticket.ticket_id, ancestor.stderr,
            ))),
        }
    }

    // Stage 1: batched early_conflicts + combined door/merge.rs & .gitattributes classification.
    let pending_tips: Vec<&str> = pending_tickets.iter().map(|t| t.tip.as_str()).collect();
    let stage1_records = batch_merge_tree(&git, &base_sha, &pending_tips).map_err(runtime_err)?;
    let stage1_paths: Vec<String> = stage1_records.iter().flat_map(|r| r.conflict_paths.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
    let mut attr_cache = BTreeMap::new();
    batch_check_attrs(&git, &base_sha, &stage1_paths, &mut attr_cache).map_err(runtime_err)?;

    let policy = MergePolicy::default_policy();
    let (mut early_conflicts, mut auto_resolvable_only, mut stage2_eligible) = (Vec::new(), Vec::new(), Vec::new());
    let mut auto_resolvable_excluded_ids: Vec<String> = Vec::new();
    let mut all_divergent: BTreeMap<String, Value> = BTreeMap::new();
    for (ticket, rec) in pending_tickets.into_iter().zip(stage1_records) {
        if rec.clean {
            stage2_eligible.push((ticket, rec.tree_oid));
            continue;
        }
        let classified = classify_paths(&rec.conflict_paths, &policy, &attr_cache);
        for (p, v) in &classified.divergent_or_unsupported { all_divergent.entry(p.clone()).or_insert_with(|| v.clone()); }
        let entry = conflict_json(ticket, &rec.conflict_paths, &classified);
        if classified.real_paths.is_empty() {
            auto_resolvable_excluded_ids.push(ticket.ticket_id.clone());
            auto_resolvable_only.push(entry);
        } else {
            early_conflicts.push(entry);
        }
    }

    // Stage 2: priority-ordered batch formation & pure virtual merge-tree composition.
    let mut acc_tree = base_tree.clone();
    let (mut batch_ids, mut batch_tips, mut deferred_ids, mut deferred_conflicts) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (ticket, stage1_tree) in stage2_eligible {
        if batch_ids.len() >= snap.train_max { break; }
        if batch_tips.is_empty() {
            acc_tree = stage1_tree;
            batch_ids.push(ticket.ticket_id.clone());
            batch_tips.push(ticket.tip.clone());
            continue;
        }
        let Some(mb) = find_merge_base(&git, &base_sha, &batch_tips, &ticket.tip).map_err(runtime_err)? else {
            deferred_ids.push(ticket.ticket_id.clone());
            let empty = ClassifiedPaths { real_paths: Vec::new(), auto_resolvable_paths: Vec::new(), path_classes: BTreeMap::new(), divergent_or_unsupported: BTreeMap::new() };
            deferred_conflicts.push(conflict_json(ticket, &[], &empty));
            continue;
        };
        let step = merge_tree_step(&git, &base_sha, &mb, &acc_tree, &ticket.tip).map_err(runtime_err)?;
        if step.clean {
            acc_tree = step.tree_oid;
            batch_ids.push(ticket.ticket_id.clone());
            batch_tips.push(ticket.tip.clone());
        } else {
            batch_check_attrs(&git, &base_sha, &step.conflict_paths, &mut attr_cache).map_err(runtime_err)?;
            let classified = classify_paths(&step.conflict_paths, &policy, &attr_cache);
            for (p, v) in &classified.divergent_or_unsupported { all_divergent.entry(p.clone()).or_insert_with(|| v.clone()); }
            if classified.real_paths.is_empty() && !classified.auto_resolvable_paths.is_empty()
                && !auto_resolvable_excluded_ids.contains(&ticket.ticket_id)
            {
                auto_resolvable_excluded_ids.push(ticket.ticket_id.clone());
            }
            deferred_ids.push(ticket.ticket_id.clone());
            deferred_conflicts.push(conflict_json(ticket, &step.conflict_paths, &classified));
        }
    }

    let composed_tree = (!batch_ids.is_empty()).then_some(acc_tree);

    let mut parity_incomplete_reasons: Vec<String> = Vec::new();
    if !snap.tickets_frozen {
        parity_incomplete_reasons.push("mutable_queue_ticket_read".to_owned());
    }
    if !is_sha1_40(&snap.base_spec) {
        parity_incomplete_reasons.push("non_oid_base".to_owned());
    }
    if bounded.iter().any(|t| !is_sha1_40(&t.tip)) {
        parity_incomplete_reasons.push("non_oid_ticket_tip".to_owned());
    }
    if queue_depth > cfg.max_tips {
        parity_incomplete_reasons.push("max_tips_truncated".to_owned());
    }
    if !snap.missing_ticket_ids.is_empty() {
        parity_incomplete_reasons.push("missing_ticket_ids".to_owned());
    }
    if !missing_tip_ids.is_empty() {
        parity_incomplete_reasons.push("missing_tip_commits".to_owned());
    }
    if !auto_resolvable_excluded_ids.is_empty() {
        parity_incomplete_reasons.push(format!(
            "auto_resolvable_excluded_from_composition:{}",
            auto_resolvable_excluded_ids.join(",")
        ));
    }
    let parity_strict = parity_incomplete_reasons.is_empty();
    let parity_status = if parity_strict { "complete" } else { "incomplete" };

    // Stage 3: optional read-only plan_delta integration + JSON output.
    let plan_delta_val = match (cfg.journal.as_deref(), composed_tree.as_deref()) {
        (Some(jp), Some(tree)) => Some(compute_shadow_plan_delta(&cfg, &git, jp, &base_sha, &base_tree, tree).map_err(runtime_err)?),
        _ => None,
    };
    let report = json!({
        "v": 1,
        "snapshot_mode": snap.snapshot_mode,
        "base": base_sha,
        "base_tree": base_tree,
        "queue_depth": queue_depth,
        "p0_depth": p0_depth,
        "missing_ticket_ids": snap.missing_ticket_ids,
        "early_conflicts": early_conflicts,
        "auto_resolvable_only": auto_resolvable_only,
        "divergent_or_unsupported_paths": all_divergent.into_values().collect::<Vec<Value>>(),
        "missing_tip_ids": missing_tip_ids,
        "already_ids": already_ids,
        "batch_ids": batch_ids,
        "batch_tips": batch_tips,
        "composed_tree": composed_tree,
        "deferred_ids": deferred_ids,
        "deferred_conflicts": deferred_conflicts,
        "parity_status": parity_status,
        "parity_strict": parity_strict,
        "parity_incomplete_reasons": parity_incomplete_reasons,
        "parity_excluded_auto_resolvable_ids": auto_resolvable_excluded_ids,
        "plan_delta": plan_delta_val,
    });
    let encoded = serde_json::to_string(&report).map_err(|e| runtime_err(format!("json encode: {e}")))?;
    writeln!(stdout, "{encoded}").map_err(|e| runtime_err(format!("stdout write failed: {e}")))?;
    if cfg.strict_parity && !parity_strict {
        return Err(runtime_err(format!(
            "shadow-train: strict parity incomplete: {}",
            parity_incomplete_reasons.join("; ")
        )));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::Value;

    use super::super::cli::run_with_io;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "fleet-shadow-train-{tag}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "shadow-test")
            .env("GIT_AUTHOR_EMAIL", "shadow-test@example.invalid")
            .env("GIT_COMMITTER_NAME", "shadow-test")
            .env("GIT_COMMITTER_EMAIL", "shadow-test@example.invalid")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
            args,
            repo.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(path, content).expect("write file");
    }

    fn init_bare_and_work(root: &Path) -> (PathBuf, PathBuf, String) {
        let bare = root.join("origin.git");
        let work = root.join("work");
        fs::create_dir_all(&bare).expect("mkdir bare");
        fs::create_dir_all(&work).expect("mkdir work");
        git(&bare, &["init", "--bare", "-b", "main"]);
        git(&work, &["init", "-b", "main"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);

        write_file(
            &work.join(".gitattributes"),
            concat!(
                "DECISIONS.md land-append\n",
                "ledger/duty*.jsonl merge=jsonl-keyed jsonl-key=id\n",
                "ledger/rows.jsonl land-regen\n",
            ),
        );
        write_file(&work.join("DECISIONS.md"), "base-decision\n");
        write_file(&work.join("ledger/duty4.jsonl"), "{\"id\":\"d0\"}\n");
        write_file(&work.join("ledger/rows.jsonl"), "{\"row\":0}\n");
        write_file(&work.join("checks/budgets.json"), "{\"duties\":[]}\n");
        write_file(
            &work.join("rust/crates/fleetd-store/src/settings/shipped_fleet.json"),
            "{\"keys\":{}}\n",
        );
        write_file(
            &work.join("rust/crates/fleetd-gates/tests/suite.rs"),
            "mod base;\n",
        );
        write_file(&work.join("tests/suite.rs"), "fn base() {}\n");
        write_file(&work.join("early_conflict.txt"), "line-base\n");
        write_file(&work.join("shared.txt"), "shared-base\n");
        write_file(&work.join("base.txt"), "hello\n");

        git(&work, &["add", "."]);
        git(&work, &["commit", "-m", "initial base"]);
        let init_sha = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["push", "-u", "origin", "main"]);
        (bare, work, init_sha)
    }

    fn make_branch_commit(
        work: &Path,
        from: &str,
        branch: &str,
        files: &[(&str, &str)],
        msg: &str,
    ) -> String {
        git(work, &["checkout", "-q", "-B", branch, from]);
        for (rel, content) in files {
            write_file(&work.join(rel), content);
        }
        git(work, &["add", "."]);
        git(work, &["commit", "-q", "-m", msg]);
        git(work, &["rev-parse", "HEAD"])
    }

    fn write_ticket(queue: &Path, name: &str, content: &str) {
        let dir = queue.join("tickets");
        fs::create_dir_all(&dir).expect("mkdir tickets");
        fs::write(dir.join(name), content).expect("write ticket");
    }

    fn run_cli(args: &[&str]) -> (i32, String, String) {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut stdin = Cursor::new(Vec::<u8>::new());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_with_io(&owned, &mut stdin, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8_lossy(&stdout).into_owned(),
            String::from_utf8_lossy(&stderr).into_owned(),
        )
    }

    fn snapshot_dir(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut map = BTreeMap::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for ent in rd.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                let bytes = fs::read(ent.path()).unwrap_or_default();
                map.insert(name, bytes);
            }
        }
        map
    }

    #[test]
    fn shadow_train_skips_already_landed_before_composition() {
        let tmp = TempDir::new("already-landed");
        let work = &tmp.path;
        git(work, &["init", "-b", "main"]);
        write_file(&work.join("shared.txt"), "old\n");
        git(work, &["add", "shared.txt"]);
        git(work, &["commit", "-qm", "already landed ancestor"]);
        let stale = git(work, &["rev-parse", "HEAD"]);
        let fork = make_branch_commit(work, &stale, "main", &[("shared.txt", "fork\n")], "fork");
        let base = make_branch_commit(work, &fork, "main", &[("shared.txt", "base\n")], "base");
        let first = make_branch_commit(work, &fork, "first", &[("first.txt", "1\n")], "first");
        let second = make_branch_commit(work, &base, "second", &[("second.txt", "2\n")], "second");

        // A real merge uses the fork, not the stale ancestor. The first keeper
        // did not edit shared.txt; using stale as its merge base invents a conflict.
        assert_eq!(git(work, &["merge-base", &base, &first]), fork);
        git(work, &["checkout", "-q", "--detach", &base]);
        for tip in [&first, &second] {
            git(work, &["merge", "--no-ff", "-qm", "merge keeper", tip]);
        }
        let expected_tree = git(work, &["rev-parse", "HEAD^{tree}"]);
        let snapshot = work.join("snapshot.json");
        write_file(&snapshot, &serde_json::json!({
            "base": base,
            "train_max": 2,
            "tickets": [
                {"ticket_id": "stale", "tip": stale, "priority": "p0"},
                {"ticket_id": "first", "tip": first},
                {"ticket_id": "at-base", "tip": base},
                {"ticket_id": "second", "tip": second},
            ]
        }).to_string());
        let (code, stdout, stderr) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--snapshot", snapshot.to_str().unwrap(), "--strict-parity",
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let doc: Value = serde_json::from_str(&stdout).expect("valid stdout JSON");
        assert_eq!(doc["deferred_ids"], serde_json::json!([]), "report={doc}");
        assert_eq!(doc["early_conflicts"], serde_json::json!([]));
        assert_eq!(doc["already_ids"], serde_json::json!(["stale", "at-base"]));
        assert_eq!(doc["batch_ids"], serde_json::json!(["first", "second"]));
        assert_eq!(doc["batch_tips"], serde_json::json!([first, second]));
        assert_eq!(doc["composed_tree"], expected_tree);
    }

    #[test]
    fn shadow_train_six_tip_representative_batch_matches_real_git_merge() {
        let tmp = TempDir::new("six-tip");
        let (_bare, work, init_sha) = init_bare_and_work(&tmp.path);

        // Tip 3 branches off init_sha BEFORE main advances on early_conflict.txt.
        let tip3 = make_branch_commit(
            &work,
            &init_sha,
            "lane/t3-conflict",
            &[("early_conflict.txt", "line-from-t3\n")],
            "t3 conflicts with main",
        );

        let base_sha = make_branch_commit(
            &work,
            &init_sha,
            "main",
            &[("early_conflict.txt", "line-from-main\n")],
            "main advance",
        );
        git(&work, &["push", "-q", "origin", "main"]);

        let tip1 = make_branch_commit(&work, &base_sha, "lane/t1", &[("a.txt", "a1\n")], "t1");
        let tip2_p0 = make_branch_commit(&work, &base_sha, "lane/t2-p0", &[("p0.txt", "urgent\n")], "t2 p0");
        let tip4 = make_branch_commit(&work, &base_sha, "lane/t4", &[("shared.txt", "from-t4\n")], "t4");
        let tip5_defer = make_branch_commit(&work, &base_sha, "lane/t5-defer", &[("shared.txt", "from-t5\n")], "t5");
        let tip6 = make_branch_commit(&work, &base_sha, "lane/t6", &[("b.txt", "b6\n")], "t6");
        let tip7 = make_branch_commit(&work, &base_sha, "lane/t7", &[("c.txt", "c7\n")], "t7");
        let tip8 = make_branch_commit(&work, &base_sha, "lane/t8", &[("d.txt", "d8\n")], "t8");
        let tip9_overflow = make_branch_commit(&work, &base_sha, "lane/t9", &[("e.txt", "e9\n")], "t9");
        git(&work, &["checkout", "-q", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "1001-1-1", &format!("tip {tip1}\npriority normal\nseat neon\nenqueued_ns 1001\n"));
        write_ticket(&queue, "1002-1-2", &format!("tip={tip2_p0}\npriority=p0\nseat=codex\nenqueued_ns=1002\npregate green base={base_sha} gate=0000000000000000000000000000000000000000000000000000000000000001\n"));
        write_ticket(&queue, "1003-1-3", &format!("tip {tip3}\npriority normal\nenqueued_ns 1003\n"));
        write_ticket(&queue, "1004-1-4", &format!("tip {tip4}\npriority normal\nenqueued_ns 1004\n"));
        write_ticket(&queue, "1005-1-5", &format!("tip {tip5_defer}\npriority normal\nenqueued_ns 1005\n"));
        write_ticket(&queue, "1006-1-6", &format!("tip {tip6}\npriority normal\nenqueued_ns 1006\n"));
        write_ticket(&queue, "1007-1-7", &format!("tip {tip7}\npriority normal\nenqueued_ns 1007\n"));
        write_ticket(&queue, "1008-1-8", &format!("tip {tip8}\npriority normal\nenqueued_ns 1008\n"));
        write_ticket(&queue, "1009-1-9", &format!("tip {tip9_overflow}\npriority normal\nenqueued_ns 1009\n"));

        let (code, stdout, stderr) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(),
            "--base", &base_sha, "--train-max", "6",
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let stdout_lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(stdout_lines.len(), 1, "expected single JSON line on stdout");
        let doc: Value = serde_json::from_str(stdout_lines[0]).expect("valid json");
        assert_eq!(doc["v"], 1);
        assert_eq!(doc["base"], base_sha);
        assert_eq!(doc["queue_depth"], 9);
        assert_eq!(doc["p0_depth"], 1);

        let early = doc["early_conflicts"].as_array().expect("early_conflicts");
        assert_eq!(early.len(), 1, "early={early:?}");
        assert_eq!(early[0]["ticket_id"], "1003-1-3");
        assert_eq!(early[0]["path_classes"]["early_conflict.txt"], "real_conflict");

        let batch_ids: Vec<&str> = doc["batch_ids"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(batch_ids, vec!["1002-1-2", "1001-1-1", "1004-1-4", "1006-1-6", "1007-1-7", "1008-1-8"]);
        let deferred_ids: Vec<&str> = doc["deferred_ids"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(deferred_ids, vec!["1005-1-5"]);

        // Compare composed_tree against a REAL multi-step git merge in an independent clone.
        let verify_wt = tmp.path.join("verify-merge");
        git(&tmp.path, &["clone", "-q", work.to_str().unwrap(), verify_wt.to_str().unwrap()]);
        git(&verify_wt, &["checkout", "-q", "--detach", &base_sha]);
        for tip in [&tip2_p0, &tip1, &tip4, &tip6, &tip7, &tip8] {
            git(&verify_wt, &["merge", "--no-ff", "-q", "-m", "merge", tip]);
        }
        let real_tree = git(&verify_wt, &["rev-parse", "HEAD^{tree}"]);
        assert_eq!(doc["composed_tree"].as_str(), Some(real_tree.as_str()));

        // Stage 3: verify --journal integrates with plan_delta (Needed -> record green -> Reused)
        // without creating or modifying the journal file.
        let journal = tmp.path.join("door.journal.jsonl");
        let (code_j1, out_j1, err_j1) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha, "--train-max", "6",
            "--journal", journal.to_str().unwrap(),
            "--gate-env-digest", "env-shadow-v1", "--manifest-commit-pin", &base_sha,
        ]);
        assert_eq!(code_j1, 0, "stderr={err_j1}");
        assert!(!journal.exists(), "shadow-train must never create a missing --journal file");
        let doc_j1: Value = serde_json::from_str(out_j1.trim()).expect("valid json");
        let needed = doc_j1["plan_delta"]["needed"].as_array().expect("plan_delta.needed");
        assert_eq!(needed.len(), 1);
        let digest = needed[0]["input_digest"].as_str().unwrap().to_owned();

        let (code_rv, _, err_rv) = run_cli(&[
            "record-verdict", "--journal", journal.to_str().unwrap(),
            "--compose-id", "c-shadow-1", "--selection-id", "train-gate",
            "--status", "green", "--job-id", "job_reused_1234",
            "--input-digest", &digest, "--gate-env-digest", "env-shadow-v1",
            "--base-commit", &base_sha, "--composed-commit", &base_sha, "--composed-tree", &real_tree,
        ]);
        assert_eq!(code_rv, 0, "record-verdict stderr={err_rv}");

        let journal_bytes_before = fs::read(&journal).expect("read journal before");
        let journal_mtime_before = fs::metadata(&journal).expect("stat journal before").modified().expect("mtime before");
        let (code_j2, out_j2, err_j2) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha, "--train-max", "6",
            "--journal", journal.to_str().unwrap(),
            "--gate-env-digest", "env-shadow-v1", "--manifest-commit-pin", &base_sha,
        ]);
        assert_eq!(code_j2, 0, "stderr={err_j2}");
        assert_eq!(fs::read(&journal).expect("read journal after"), journal_bytes_before);
        assert_eq!(fs::metadata(&journal).expect("stat journal after").modified().expect("mtime after"), journal_mtime_before);
        let doc_j2: Value = serde_json::from_str(out_j2.trim()).expect("valid json");
        assert_eq!(doc_j2["plan_delta"]["needed"].as_array().unwrap().len(), 0);
        let reused = doc_j2["plan_delta"]["reused"].as_array().unwrap();
        assert_eq!(reused.len(), 1);
        assert_eq!(reused[0]["original_job_id"], "job_reused_1234");
    }

    #[test]
    fn shadow_train_withdrawal_dot_ticket_and_symlink_fail_closed() {
        let tmp = TempDir::new("tickets-edge");
        let (_bare, work, base_sha) = init_bare_and_work(&tmp.path);
        let tip_keep = make_branch_commit(&work, &base_sha, "lane/keep", &[("k.txt", "1\n")], "k");
        let tip_gone = make_branch_commit(&work, &base_sha, "lane/gone", &[("g.txt", "1\n")], "g");
        let tip_dot = make_branch_commit(&work, &base_sha, "lane/dot", &[("d.txt", "1\n")], "d");
        let tip_done = make_branch_commit(&work, &base_sha, "lane/done", &[("x.txt", "1\n")], "x");
        git(&work, &["checkout", "-q", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "2001-1-1", &format!("tip {tip_keep}\npriority normal\n"));
        write_ticket(&queue, "2002-1-2", &format!("tip {tip_gone}\npriority normal\n"));
        write_ticket(&queue, ".2003-1-3", &format!("tip {tip_dot}\npriority normal\n"));
        write_ticket(&queue, "2004-1-4", &format!("tip {tip_done}\npriority normal\n"));
        fs::create_dir_all(queue.join("results")).expect("mkdir results");
        fs::write(queue.join("results/2004-1-4"), "RESULT pushed\n").expect("write result");
        fs::remove_file(queue.join("tickets/2002-1-2")).expect("withdraw ticket");

        let (code, stdout, stderr) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let doc: Value = serde_json::from_str(stdout.trim()).expect("valid json");
        assert_eq!(doc["queue_depth"], 1);
        assert_eq!(doc["batch_ids"], serde_json::json!(["2001-1-1"]));

        let outside = tmp.path.join("outside-ticket");
        fs::write(&outside, format!("tip {tip_keep}\npriority normal\n")).expect("write outside");
        symlink(&outside, queue.join("tickets/2005-1-5")).expect("create symlink ticket");

        let (code_sym, _, err_sym) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
        ]);
        assert_ne!(code_sym, 0, "symlink ticket must fail closed");
        assert!(err_sym.to_lowercase().contains("symlink") || err_sym.contains("2005-1-5"), "err={err_sym}");
    }

    #[test]
    fn shadow_train_is_strictly_read_only() {
        let tmp = TempDir::new("read-only");
        let (bare, work, base_sha) = init_bare_and_work(&tmp.path);
        let tip1 = make_branch_commit(&work, &base_sha, "lane/ro1", &[("ro1.txt", "1\n")], "ro1");
        let tip2 = make_branch_commit(&work, &base_sha, "lane/ro2", &[("ro2.txt", "2\n")], "ro2");
        git(&work, &["checkout", "-q", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "3001-1-1", &format!("tip {tip1}\npriority p0\n"));
        write_ticket(&queue, "3002-1-2", &format!("tip {tip2}\npriority normal\n"));
        fs::create_dir_all(queue.join("results")).expect("mkdir results");
        fs::write(queue.join("results/old-ticket"), "RESULT pushed abc\n").expect("write result");

        let missing_journal = tmp.path.join("missing.journal.jsonl");
        let existing_journal = tmp.path.join("existing.journal.jsonl");
        let (code_rv, _, err_rv) = run_cli(&[
            "record-verdict", "--journal", existing_journal.to_str().unwrap(),
            "--compose-id", "c-ro-1", "--selection-id", "train-gate",
            "--status", "green", "--job-id", "job_ro_1234",
            "--input-digest", "0000000000000000000000000000000000000000000000000000000000000000",
            "--gate-env-digest", "env-ro-v1",
            "--base-commit", &base_sha, "--composed-commit", &base_sha, "--composed-tree", &base_sha,
        ]);
        assert_eq!(code_rv, 0, "record-verdict stderr={err_rv}");

        let main_before_bare = git(&bare, &["rev-parse", "refs/heads/main"]);
        let main_before_work = git(&work, &["rev-parse", "refs/heads/main"]);
        let refs_before_bare = git(&bare, &["for-each-ref"]);
        let refs_before_work = git(&work, &["for-each-ref"]);
        let status_before = git(&work, &["status", "--porcelain"]);
        let tickets_before = snapshot_dir(&queue.join("tickets"));
        let results_before = snapshot_dir(&queue.join("results"));
        let journal_bytes_before = fs::read(&existing_journal).expect("read journal before");
        let journal_mtime_before = fs::metadata(&existing_journal)
            .expect("stat journal before")
            .modified()
            .expect("mtime before");

        let (code, stdout, stderr) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
            "--journal", missing_journal.to_str().unwrap(),
            "--gate-env-digest", "env-ro-v1", "--manifest-commit-pin", &base_sha,
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        assert!(!missing_journal.exists(), "missing --journal must not be created");

        let (code2, stdout2, stderr2) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
            "--journal", existing_journal.to_str().unwrap(),
            "--gate-env-digest", "env-ro-v1", "--manifest-commit-pin", &base_sha,
        ]);
        assert_eq!(code2, 0, "stderr={stderr2} stdout={stdout2}");

        assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"]), main_before_bare);
        assert_eq!(git(&work, &["rev-parse", "refs/heads/main"]), main_before_work);
        assert_eq!(git(&bare, &["for-each-ref"]), refs_before_bare);
        assert_eq!(git(&work, &["for-each-ref"]), refs_before_work);
        assert_eq!(git(&work, &["status", "--porcelain"]), status_before);
        assert_eq!(snapshot_dir(&queue.join("tickets")), tickets_before);
        assert_eq!(snapshot_dir(&queue.join("results")), results_before);
        assert_eq!(fs::read(&existing_journal).expect("read journal after"), journal_bytes_before);
        assert_eq!(
            fs::metadata(&existing_journal).expect("stat journal after").modified().expect("mtime after"),
            journal_mtime_before,
            "--journal mtime must be untouched"
        );
    }

    #[test]
    fn shadow_train_rejects_out_flag_and_writes_nothing() {
        let tmp = TempDir::new("reject-out");
        let (_bare, work, base_sha) = init_bare_and_work(&tmp.path);
        let tip = make_branch_commit(&work, &base_sha, "lane/out-test", &[("o.txt", "1\n")], "o");
        git(&work, &["checkout", "-q", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "7001-1-1", &format!("tip {tip}\npriority normal\n"));

        let new_out = tmp.path.join("shadow_runs.jsonl");
        let (code_new, out_new, err_new) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
            "--out", new_out.to_str().unwrap(),
        ]);
        assert_eq!(code_new, 2, "passing --out must fail closed as a usage error (stderr={err_new})");
        assert!(out_new.is_empty(), "rejected --out must emit nothing to stdout: {out_new}");
        assert!(err_new.contains("unknown arg") && err_new.contains("--out"), "err={err_new}");
        assert!(!new_out.exists(), "rejected --out must not create target file");

        let existing_journal = tmp.path.join("door.journal.jsonl");
        fs::write(&existing_journal, "{\"existing\":true}\n").expect("write existing file");
        let bytes_before = fs::read(&existing_journal).expect("read before");
        let mtime_before = fs::metadata(&existing_journal).expect("stat before").modified().expect("mtime before");

        let (code_ex, out_ex, err_ex) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
            "--journal", existing_journal.to_str().unwrap(),
            "--out", existing_journal.to_str().unwrap(),
        ]);
        assert_eq!(code_ex, 2, "passing --out targeting journal must fail closed (stderr={err_ex})");
        assert!(out_ex.is_empty(), "rejected --out must emit nothing to stdout: {out_ex}");
        assert!(err_ex.contains("unknown arg") && err_ex.contains("--out"), "err={err_ex}");
        assert_eq!(fs::read(&existing_journal).expect("read after"), bytes_before);
        assert_eq!(
            fs::metadata(&existing_journal).expect("stat after").modified().expect("mtime after"),
            mtime_before,
            "rejected --out must leave existing file untouched"
        );
    }

    #[test]
    fn shadow_train_classifies_auto_resolvable_vs_real_conflicts() {
        let tmp = TempDir::new("classify");
        let (_bare, work, init_sha) = init_bare_and_work(&tmp.path);

        let tip_auto = make_branch_commit(
            &work,
            &init_sha,
            "lane/auto-only",
            &[
                ("DECISIONS.md", "base-decision\ntip-a-decision\n"),
                ("ledger/duty4.jsonl", "{\"id\":\"d0\"}\n{\"id\":\"a1\"}\n"),
                ("ledger/rows.jsonl", "{\"row\":0}\n{\"row\":\"a\"}\n"),
                ("checks/budgets.json", "{\"duties\":[{\"duty\":4,\"budget\":33601}]}\n"),
                ("rust/crates/fleetd-store/src/settings/shipped_fleet.json", "{\"keys\":{\"a\":1}}\n"),
                ("rust/crates/fleetd-gates/tests/suite.rs", "mod base;\nmod a;\n"),
            ],
            "auto-resolvable conflicts only",
        );

        // Tip B conflicts on root tests/suite.rs (non-crate hotspot) + early_conflict.txt (real conflict).
        let tip_real = make_branch_commit(
            &work,
            &init_sha,
            "lane/real-conflict",
            &[
                ("tests/suite.rs", "fn base() {}\nfn tip_b() {}\n"),
                ("early_conflict.txt", "line-b\n"),
            ],
            "real conflict",
        );

        let base_sha = make_branch_commit(
            &work,
            &init_sha,
            "main",
            &[
                ("DECISIONS.md", "base-decision\nmain-decision\n"),
                ("ledger/duty4.jsonl", "{\"id\":\"d0\"}\n{\"id\":\"m1\"}\n"),
                ("ledger/rows.jsonl", "{\"row\":0}\n{\"row\":\"m\"}\n"),
                ("checks/budgets.json", "{\"duties\":[{\"duty\":4,\"budget\":33602}]}\n"),
                ("rust/crates/fleetd-store/src/settings/shipped_fleet.json", "{\"keys\":{\"m\":1}}\n"),
                ("rust/crates/fleetd-gates/tests/suite.rs", "mod base;\nmod m;\n"),
                ("tests/suite.rs", "fn base() {}\nfn main_fn() {}\n"),
                ("early_conflict.txt", "line-main\n"),
            ],
            "main advance",
        );
        git(&work, &["push", "-q", "origin", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "4001-1-1", &format!("tip {tip_auto}\npriority normal\n"));
        write_ticket(&queue, "4002-1-2", &format!("tip {tip_real}\npriority normal\n"));

        let (code, stdout, stderr) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let doc: Value = serde_json::from_str(stdout.trim()).expect("valid json");

        let early = doc["early_conflicts"].as_array().unwrap();
        assert_eq!(early.len(), 1, "early={early:?}");
        assert_eq!(early[0]["ticket_id"], "4002-1-2");
        assert_eq!(early[0]["path_classes"]["tests/suite.rs"], "hotspot:suite_rs");
        assert_eq!(early[0]["path_classes"]["early_conflict.txt"], "real_conflict");

        let auto_only = doc["auto_resolvable_only"].as_array().unwrap();
        assert_eq!(auto_only.len(), 1, "auto_only={auto_only:?}");
        assert_eq!(auto_only[0]["ticket_id"], "4001-1-1");
        let classes = auto_only[0]["path_classes"].as_object().unwrap();
        assert_eq!(classes.len(), 6, "classes={classes:?}");
        assert_eq!(classes["DECISIONS.md"], "attr:land-append");
        assert_eq!(classes["ledger/duty4.jsonl"], "attr:jsonl-keyed");
        assert_eq!(classes["ledger/rows.jsonl"], "attr:land-regen");
        assert_eq!(classes["checks/budgets.json"], "door:duty_budgets");
        assert_eq!(classes["rust/crates/fleetd-store/src/settings/shipped_fleet.json"], "door:keyed_json");
        assert_eq!(classes["rust/crates/fleetd-gates/tests/suite.rs"], "door:mod_decl_union");

        let div = doc["divergent_or_unsupported_paths"].as_array().unwrap();
        let div_by_path: BTreeMap<&str, &Value> = div.iter().map(|v| (v["path"].as_str().unwrap(), v)).collect();
        assert_eq!(div_by_path["checks/budgets.json"]["kind"], "door_only");
        assert_eq!(div_by_path["rust/crates/fleetd-store/src/settings/shipped_fleet.json"]["kind"], "door_only");
        assert_eq!(div_by_path["rust/crates/fleetd-gates/tests/suite.rs"]["kind"], "door_only");
        assert_eq!(div_by_path["ledger/rows.jsonl"]["kind"], "attr_regen_only");
        assert_eq!(div_by_path["tests/suite.rs"]["kind"], "unsupported_hotspot");
        assert_eq!(div_by_path["early_conflict.txt"]["kind"], "unsupported_conflict");
        assert_eq!(div_by_path["DECISIONS.md"]["kind"], "attr_only");
        assert!(!div_by_path.contains_key("ledger/duty4.jsonl"));
    }

    #[test]
    fn shadow_train_immutable_snapshot_and_ticket_ids_replay() {
        let tmp = TempDir::new("immutable-snap");
        let (_bare, work, base_sha) = init_bare_and_work(&tmp.path);
        let tip_a = make_branch_commit(&work, &base_sha, "lane/a", &[("a.txt", "a\n")], "a");
        let tip_b = make_branch_commit(&work, &base_sha, "lane/b", &[("b.txt", "b\n")], "b");
        let tip_c = make_branch_commit(&work, &base_sha, "lane/c", &[("c.txt", "c\n")], "c");
        git(&work, &["checkout", "-q", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "5001-1-1", &format!("tip {tip_a}\npriority normal\n"));
        write_ticket(&queue, "5002-1-2", &format!("tip {tip_b}\npriority p0\n"));
        write_ticket(&queue, "5003-1-3", &format!("tip {tip_c}\npriority normal\n"));

        let (code1, out1, err1) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(), "--base", &base_sha,
            "--ticket-ids", "5003-1-3,5001-1-1,5999-missing",
        ]);
        assert_eq!(code1, 0, "stderr={err1} stdout={out1}");
        let doc1: Value = serde_json::from_str(out1.trim()).expect("valid json");
        assert_eq!(doc1["snapshot_mode"], "ticket_ids");
        assert_eq!(doc1["batch_ids"], serde_json::json!(["5003-1-3", "5001-1-1"]));
        assert_eq!(doc1["missing_ticket_ids"], serde_json::json!(["5999-missing"]));

        let snap_file = tmp.path.join("pass-snapshot.json");
        fs::write(
            &snap_file,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": base_sha,
                "train_max": 2,
                "tickets": [
                    {"ticket_id": "snap-2", "tip": tip_b, "priority": "normal"},
                    {"ticket_id": "snap-1", "tip": tip_a, "priority": "p0"},
                    {"ticket_id": "snap-3", "tip": tip_c, "priority": "normal"},
                ]
            })).unwrap(),
        ).expect("write snapshot");

        let (code2, out2, err2) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--snapshot", snap_file.to_str().unwrap(),
        ]);
        assert_eq!(code2, 0, "stderr={err2} stdout={out2}");
        let doc2: Value = serde_json::from_str(out2.trim()).expect("valid json");
        assert_eq!(doc2["snapshot_mode"], "snapshot");
        assert_eq!(doc2["base"], base_sha);
        assert_eq!(doc2["batch_ids"], serde_json::json!(["snap-2", "snap-1"]));
        assert!(doc2["composed_tree"].as_str().is_some());
        assert_ne!(doc2["composed_tree"], doc1["composed_tree"]);

        let snap_ids_file = tmp.path.join("pass-snapshot-ids.json");
        fs::write(
            &snap_ids_file,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": base_sha,
                "ticket_ids": ["5002-1-2", "5001-1-1"]
            })).unwrap(),
        ).expect("write snapshot ids");
        let (code3, out3, err3) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--queue-dir", queue.to_str().unwrap(),
            "--snapshot", snap_ids_file.to_str().unwrap(),
        ]);
        assert_eq!(code3, 0, "stderr={err3} stdout={out3}");
        let doc3: Value = serde_json::from_str(out3.trim()).expect("valid json");
        assert_eq!(doc3["snapshot_mode"], "snapshot");
        assert_eq!(doc3["batch_ids"], serde_json::json!(["5002-1-2", "5001-1-1"]));
        assert_eq!(doc3["composed_tree"], doc2["composed_tree"]);

        let (code_bad, _, err_bad) = run_cli(&[
            "shadow-train", "--repo", work.to_str().unwrap(),
            "--snapshot", snap_file.to_str().unwrap(), "--base", &tip_a,
        ]);
        assert_ne!(code_bad, 0, "mismatched --base vs snapshot base must refuse");
        assert!(err_bad.contains("disagrees"), "err={err_bad}");
    }

    fn snapshot_git_objects(repo: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            let Ok(rd) = fs::read_dir(dir) else { return };
            for ent in rd.flatten() {
                let path = ent.path();
                let Ok(ft) = ent.file_type() else { continue };
                if ft.is_dir() {
                    walk(root, &path, out);
                } else if ft.is_file() {
                    let rel = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                    let bytes = fs::read(&path).unwrap_or_default();
                    out.insert(rel, bytes);
                }
            }
        }
        let objects_dir = repo.join(".git").join("objects");
        let mut out = BTreeMap::new();
        walk(&objects_dir, &objects_dir, &mut out);
        out
    }

    #[test]
    fn shadow_train_zero_writes_to_target_git_objects() {
        let tmp = TempDir::new("zero-odb-writes");
        let (_bare, work, init_sha) = init_bare_and_work(&tmp.path);
        let tip_conflict = make_branch_commit(
            &work,
            &init_sha,
            "lane/z-conflict",
            &[("early_conflict.txt", "from-conflict\n")],
            "conflict",
        );
        let base_sha = make_branch_commit(
            &work,
            &init_sha,
            "main",
            &[("early_conflict.txt", "from-main\n")],
            "main advance",
        );
        git(&work, &["push", "-q", "origin", "main"]);
        let tip1 = make_branch_commit(&work, &base_sha, "lane/z1", &[("z1.txt", "one\n")], "z1");
        let tip2 = make_branch_commit(&work, &base_sha, "lane/z2", &[("z2.txt", "two\n")], "z2");
        git(&work, &["checkout", "-q", "main"]);

        let snap_file = tmp.path.join("snap-zero.json");
        fs::write(
            &snap_file,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": base_sha,
                "train_max": 4,
                "tickets": [
                    {"ticket_id": "z-1", "tip": tip1, "priority": "normal"},
                    {"ticket_id": "z-2", "tip": tip2, "priority": "normal"},
                    {"ticket_id": "z-conflict", "tip": tip_conflict, "priority": "normal"}
                ]
            }))
            .unwrap(),
        )
        .expect("write snapshot");

        let journal = tmp.path.join("door.journal.jsonl");
        let objects_before = snapshot_git_objects(&work);
        assert!(!objects_before.is_empty(), "target .git/objects must have baseline objects");

        let (code, stdout, stderr) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--snapshot",
            snap_file.to_str().unwrap(),
            "--journal",
            journal.to_str().unwrap(),
            "--gate-env-digest",
            "env-zero-v1",
            "--manifest-commit-pin",
            &base_sha,
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        assert!(!journal.exists(), "shadow-train must never create missing --journal");
        let doc: Value = serde_json::from_str(stdout.trim()).expect("valid json");
        assert_eq!(doc["batch_ids"], serde_json::json!(["z-1", "z-2"]));
        assert!(doc["composed_tree"].as_str().is_some());
        assert_eq!(doc["plan_delta"]["needed"].as_array().unwrap().len(), 1);

        let objects_after = snapshot_git_objects(&work);
        assert_eq!(
            objects_after.keys().collect::<Vec<_>>(),
            objects_before.keys().collect::<Vec<_>>(),
            "shadow-train must write zero loose objects to target .git/objects"
        );
        assert_eq!(objects_after, objects_before);

        // Verify scratch-ODB selection digest matches door::driver::compute_selection_digest byte-for-byte.
        let base_tree = git(&work, &["rev-parse", &format!("{base_sha}^{{tree}}")]);
        let git_env = super::ScratchGitEnv::new(&work).expect("scratch env");
        let sel_entries = super::inspect_tree_entries_in(&git_env, &base_tree, &["."]).expect("sel entries");
        let tc_entries = super::inspect_tree_entries_in(&git_env, &base_tree, &["DECISIONS.md"]).expect("tc entries");
        let scratch_digest = super::hash_selection_digest(
            &base_tree,
            &sel_entries,
            &tc_entries,
            "env-zero-v1",
            &base_sha,
        )
        .expect("scratch digest");
        let driver_digest = super::super::driver::compute_selection_digest(
            &work,
            &base_tree,
            &["."],
            &["DECISIONS.md"],
            "env-zero-v1",
            &base_sha,
        )
        .expect("driver digest");
        assert_eq!(scratch_digest, driver_digest);
        let temp_odb_path = git_env.temp_objects.clone();
        drop(git_env);
        assert!(!temp_odb_path.exists(), "disposable scratch odb must be cleaned on drop");
    }

    #[test]
    fn shadow_train_strict_parity_requires_frozen_tickets_and_exact_oid_base() {
        let tmp = TempDir::new("strict-parity");
        let (_bare, work, base_sha) = init_bare_and_work(&tmp.path);
        let tip_a = make_branch_commit(&work, &base_sha, "lane/pa", &[("pa.txt", "a\n")], "pa");
        let tip_b = make_branch_commit(&work, &base_sha, "lane/pb", &[("pb.txt", "b\n")], "pb");
        git(&work, &["checkout", "-q", "main"]);

        let queue = tmp.path.join("queue");
        write_ticket(&queue, "6001-1-1", &format!("tip {tip_a}\npriority normal\n"));
        write_ticket(&queue, "6002-1-2", &format!("tip {tip_b}\npriority normal\n"));

        // Case A: frozen inline tickets + exact 40-hex base OID -> complete.
        let snap_frozen = tmp.path.join("snap-frozen.json");
        fs::write(
            &snap_frozen,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": base_sha,
                "tickets": [
                    {"ticket_id": "6001-1-1", "tip": tip_a, "priority": "normal"},
                    {"ticket_id": "6002-1-2", "tip": tip_b, "priority": "normal"}
                ]
            }))
            .unwrap(),
        )
        .expect("write frozen snap");

        let (code_ok, out_ok, err_ok) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--snapshot",
            snap_frozen.to_str().unwrap(),
            "--strict-parity",
        ]);
        assert_eq!(code_ok, 0, "stderr={err_ok} stdout={out_ok}");
        let doc_ok: Value = serde_json::from_str(out_ok.trim()).expect("valid json");
        assert_eq!(doc_ok["parity_status"], "complete");
        assert_eq!(doc_ok["parity_strict"], true);
        assert_eq!(doc_ok["parity_incomplete_reasons"], serde_json::json!([]));

        // Case B: snapshot using ticket_ids rereads mutable queue files -> incomplete.
        let snap_ids = tmp.path.join("snap-ids.json");
        fs::write(
            &snap_ids,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": base_sha,
                "ticket_ids": ["6001-1-1", "6002-1-2"]
            }))
            .unwrap(),
        )
        .expect("write snap ids");

        let (code_mut, out_mut, err_mut) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--queue-dir",
            queue.to_str().unwrap(),
            "--snapshot",
            snap_ids.to_str().unwrap(),
        ]);
        assert_eq!(code_mut, 0, "stderr={err_mut} stdout={out_mut}");
        let doc_mut: Value = serde_json::from_str(out_mut.trim()).expect("valid json");
        assert_eq!(doc_mut["parity_status"], "incomplete");
        assert_eq!(doc_mut["parity_strict"], false);
        let reasons_mut: Vec<&str> = doc_mut["parity_incomplete_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            reasons_mut.contains(&"mutable_queue_ticket_read"),
            "reasons={reasons_mut:?}"
        );

        let (code_mut_strict, out_mut_strict, err_mut_strict) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--queue-dir",
            queue.to_str().unwrap(),
            "--snapshot",
            snap_ids.to_str().unwrap(),
            "--strict-parity",
        ]);
        assert_ne!(code_mut_strict, 0, "strict-parity must fail closed on mutable queue read");
        assert!(err_mut_strict.contains("mutable_queue_ticket_read"), "err={err_mut_strict}");
        let doc_mut_strict: Value = serde_json::from_str(out_mut_strict.trim()).expect("json on strict fail");
        assert_eq!(doc_mut_strict["parity_status"], "incomplete");

        // Case C: frozen inline snapshot with mutable ref base (origin/main) -> incomplete.
        let snap_ref_base = tmp.path.join("snap-ref-base.json");
        fs::write(
            &snap_ref_base,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": "origin/main",
                "tickets": [
                    {"ticket_id": "6001-1-1", "tip": tip_a, "priority": "normal"}
                ]
            }))
            .unwrap(),
        )
        .expect("write snap ref base");

        let (code_ref, out_ref, err_ref) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--snapshot",
            snap_ref_base.to_str().unwrap(),
        ]);
        assert_eq!(code_ref, 0, "stderr={err_ref} stdout={out_ref}");
        let doc_ref: Value = serde_json::from_str(out_ref.trim()).expect("valid json");
        assert_eq!(doc_ref["parity_status"], "incomplete");
        assert_eq!(doc_ref["parity_strict"], false);
        let reasons_ref: Vec<&str> = doc_ref["parity_incomplete_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(reasons_ref.contains(&"non_oid_base"), "reasons={reasons_ref:?}");
    }

    #[test]
    fn shadow_train_auto_resolvable_excluded_marks_parity_incomplete() {
        let tmp = TempDir::new("auto-res-parity");
        let (_bare, work, init_sha) = init_bare_and_work(&tmp.path);

        let tip_auto = make_branch_commit(
            &work,
            &init_sha,
            "lane/ar-auto",
            &[
                ("DECISIONS.md", "base-decision\nauto-branch-decision\n"),
                ("checks/budgets.json", "{\"duties\":[{\"duty\":4,\"budget\":33601}]}\n"),
            ],
            "auto-resolvable branch",
        );

        let base_sha = make_branch_commit(
            &work,
            &init_sha,
            "main",
            &[
                ("DECISIONS.md", "base-decision\nmain-decision\n"),
                ("checks/budgets.json", "{\"duties\":[{\"duty\":4,\"budget\":33602}]}\n"),
            ],
            "main advance on auto-resolvable paths",
        );
        git(&work, &["push", "-q", "origin", "main"]);

        let tip_clean = make_branch_commit(
            &work,
            &base_sha,
            "lane/ar-clean",
            &[("clean_only.txt", "clean\n")],
            "clean branch",
        );
        git(&work, &["checkout", "-q", "main"]);

        let snap_file = tmp.path.join("snap-auto.json");
        fs::write(
            &snap_file,
            serde_json::to_string_pretty(&serde_json::json!({
                "base": base_sha,
                "tickets": [
                    {"ticket_id": "snap-auto", "tip": tip_auto, "priority": "normal"},
                    {"ticket_id": "snap-clean", "tip": tip_clean, "priority": "normal"}
                ]
            }))
            .unwrap(),
        )
        .expect("write snap auto");

        let (code, stdout, stderr) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--snapshot",
            snap_file.to_str().unwrap(),
        ]);
        assert_eq!(code, 0, "stderr={stderr} stdout={stdout}");
        let doc: Value = serde_json::from_str(stdout.trim()).expect("valid json");
        assert_eq!(doc["batch_ids"], serde_json::json!(["snap-clean"]));
        assert!(doc["composed_tree"].as_str().is_some());
        assert_eq!(doc["auto_resolvable_only"].as_array().unwrap().len(), 1);
        assert_eq!(doc["parity_status"], "incomplete");
        assert_eq!(doc["parity_strict"], false);
        assert_eq!(
            doc["parity_excluded_auto_resolvable_ids"],
            serde_json::json!(["snap-auto"])
        );
        let reasons: Vec<&str> = doc["parity_incomplete_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            reasons.iter().any(|r| r.contains("auto_resolvable_excluded_from_composition") && r.contains("snap-auto")),
            "reasons={reasons:?}"
        );

        let (code_strict, out_strict, err_strict) = run_cli(&[
            "shadow-train",
            "--repo",
            work.to_str().unwrap(),
            "--snapshot",
            snap_file.to_str().unwrap(),
            "--strict-parity",
        ]);
        assert_ne!(code_strict, 0, "strict-parity must fail closed when auto-resolvable tickets are excluded");
        assert!(
            err_strict.contains("auto_resolvable_excluded_from_composition"),
            "err={err_strict}"
        );
        let doc_strict: Value = serde_json::from_str(out_strict.trim()).expect("json on strict fail");
        assert_eq!(doc_strict["parity_status"], "incomplete");
    }

    #[test]
    fn shadow_train_refuses_leading_dash_and_newline_snapshot_tips() {
        let tmp = TempDir::new("tip-inject");
        let (_bare, work, base_sha) = init_bare_and_work(&tmp.path);
        for (tag, bad_tip) in [
            ("dash", "--all".to_owned()),
            ("newline", format!("{base_sha}\n{base_sha}")),
        ] {
            let snap_file = tmp.path.join(format!("snap-{tag}.json"));
            fs::write(
                &snap_file,
                serde_json::to_string(&serde_json::json!({
                    "base": base_sha,
                    "tickets": [{"ticket_id": "t-bad", "tip": bad_tip, "priority": "normal"}]
                }))
                .unwrap(),
            )
            .unwrap();
            let (code, stdout, stderr) = run_cli(&[
                "shadow-train",
                "--repo",
                work.to_str().unwrap(),
                "--snapshot",
                snap_file.to_str().unwrap(),
            ]);
            assert_ne!(code, 0, "{tag}: shadow-train must reject unsafe tip, got code=0 stdout={stdout} stderr={stderr}");
        }
    }

    #[cfg(target_os = "linux")]
    fn thread_unreaped_children() -> Vec<(u32, char)> {
        let raw = std::fs::read_to_string("/proc/thread-self/children").unwrap_or_default();
        raw.split_whitespace()
            .filter_map(|tok| tok.parse::<u32>().ok())
            .filter_map(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let after = stat.rsplit_once(')')?.1.trim_start();
                Some((pid, after.chars().next()?))
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn audit13_run_git_raw_reaps_child_on_stdin_broken_pipe() {
        let before: std::collections::HashSet<u32> =
            thread_unreaped_children().into_iter().map(|(p, _)| p).collect();
        let payload = vec![b'x'; 1024 * 1024];
        let res = super::run_git_raw(&std::env::temp_dir(), &["--version"], Some(&payload), None);
        assert!(res.is_err(), "expected broken-pipe error from run_git_raw");
        std::thread::sleep(std::time::Duration::from_millis(25));
        let leaked: Vec<(u32, char)> = thread_unreaped_children()
            .into_iter()
            .filter(|(p, _)| !before.contains(p))
            .collect();
        assert!(
            leaked.is_empty(),
            "run_git_raw leaked unreaped child/zombie after stdin write error: {leaked:?}"
        );
    }

    #[test]
    fn pending_tickets_reads_last_word_and_stage_from_the_tickets_own_files() {
        let dir = TempDir::new("pending-waits-on");
        let q = &dir.path;
        fs::create_dir_all(q.join("tickets")).unwrap();
        fs::create_dir_all(q.join("stamps")).unwrap();
        let tip = "a".repeat(40);
        let id = "1797753231164591807-1-1";
        fs::write(
            q.join("tickets").join(id),
            format!(
                "tip {tip}\ndest https://example.invalid/repo\npriority normal\nenqueued_ns 1797753231164591807\nseat seat-a\nlane lane/x\npregate green job_a {0} base={1} gate={2}\npregate restack red job_b {0} base={1} gate={2}\n",
                "c".repeat(40), "b".repeat(40), "d".repeat(64)
            ),
        )
        .unwrap();
        fs::write(q.join("stamps").join(id), "queued 1797753231.100\ntrain_start 1797753300.000\n").unwrap();
        let id_unknown = "1797753231164591808-2-2";
        fs::write(q.join("tickets").join(id_unknown), format!("tip {tip}\npriority normal\nenqueued_ns 1797753231164591808\n")).unwrap();
        fs::write(q.join("stamps").join(id_unknown), "bisect 1797753301.000 job_x\n").unwrap();
        let id_plain = "1797753231164591809-3-3";
        fs::write(q.join("tickets").join(id_plain), format!("tip {tip}\npriority normal\nenqueued_ns 1797753231164591809\n")).unwrap();
        let got = super::pending_tickets(q).unwrap();
        let by = |i: &str| got.iter().find(|t| t.ticket_id == i).unwrap_or_else(|| panic!("missing {i}"));
        let a = by(id);
        let lw = a.last_word.as_deref().unwrap_or("");
        assert!(lw.starts_with("restack red job_b ") && lw.contains(&"c".repeat(40)), "the last pre-gate/restack line wins: {lw}");
        assert!(!lw.contains("base=") && !lw.contains("gate="), "base=/gate= fields are dropped from the word: {lw}");
        assert_eq!(a.stage.as_deref(), Some("train"));
        assert_eq!(a.since_ns, Some(1_797_753_300_000_000_000));
        let u = by(id_unknown);
        assert_eq!(u.last_word, None);
        assert_eq!(u.stage.as_deref(), Some("bisect"), "an unknown stamp word is reported as itself, never misfiled as queue");
        let p = by(id_plain);
        assert_eq!((p.last_word.as_deref(), p.stage.as_deref(), p.since_ns), (None, None, None));
    }
}
