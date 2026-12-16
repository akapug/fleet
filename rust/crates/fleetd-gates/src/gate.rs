//! The declared gate's decisions, as a pure module: what a project declares, whether a plan may run,
//! how a gate fans out into shards, and whether the evidence its jobs bring back may become one union
//! receipt. It submits no job, reads no file, and runs no git: the fab seam submits, the receipt codec
//! decodes and hashes, the fs layer reads. This module decides.
//!
//! Ported from gen3 `ce667d6876` (the pinned reference for duty 4):
//!
//! - declaration shape, `fabd/gateread.py:72` `full_ref` and `:80` `validate` (every branch below cites its line);
//! - baseline pinning, `fabd/gateread.py:179` `pin` (the git read is the caller's; the refusal is here);
//! - shard planning, `fabd/gate.py:835` `shard_count` and `:1215` `run_sharded`'s needs-vs-count choice;
//! - module-need grouping, `fabd/gate.py:565` `need_groups` and `:591` the `NEEDS_WORD` check
//!   (`fabd/gatereceipt.py:95`);
//! - the declared command's argv reading, `fabd/gate.py:432` `_unittest_words`;
//! - the shard inventory, `fabd/gate.py:847` `canonical_inventory`;
//! - a job id's two spellings, `fabd/gate.py:883` `names_job`;
//! - the import door's binding, `fabd/gate.py:310` `check`;
//! - the union receipt, `fabd/gate.py:894` `union_receipt` (each fail-closed branch cites its line);
//! - a held-back module block, `fabd/gatereceipt.py:837` `merge_unrun` and `:845` `unrun_text`.
//!
//! Deliberately NOT covered, named so no reader assumes it is here:
//!
//! - **Job submission and following** (`fabd/gate.py:614` `submit`, `:655` `_submit_once`, `:1065` `fanout`,
//!   `:1266` `follow_shards`, `:1012` `FabdShards`): these call the fabd client and are duty 3's seam, not a
//!   decision. The gate hands a `Plan` and a `Want` to that seam.
//! - **`declaration`'s registry read** (`fabd/gateread.py:131`): reading `registry.json`/`registry-authored.json`
//!   and choosing a project is duty 11's store and duty 1's route read. The caller resolves a `DeclMap` and
//!   passes the project it found; this module validates the block.
//! - **The filesystem walks** `discovered_needs` (`fabd/gate.py:498`) and `suite_module_names` (`:546`): they
//!   `git grep`, `os.walk` and open files. Callers supply the module→needs map; the grouping rule is here.
//! - **Artifact file reads** `read_artifact` (`fabd/gate.py:287`) and `read_shard` (`:863`): decoding bytes to a
//!   row/report/inventory is the receipt codec's job (border 2: the receipt owns the row grammar and
//!   `receipt_id`; the gate owns submission and the union decision, and never recomputes content identity —
//!   a `ShardRow` arrives with its `computed_id` already produced by the codec).
//! - **The ssh gateway** (`fabd/gateway.py`): an unprivileged sshd and key file, infrastructure around the
//!   door, not a gate decision.
//! - **The `fab gate show/list/join/import/reconcile` verbs' printing and dispatch** (`fabd/gate.py:1381`+):
//!   argv parsing and console rendering belong to the words/console crates.
//!
//! The one question this module must answer for itself, because a gate that cannot is a codec, not a gate:
//! what can a caller leave out and still pass? See [`ImportedReceipt`] and [`Union::is_land_grade`]. gen3's
//! import door (`fabd/gate.py:330`) accepts a fetched artifact even when the caller passes no job it expected,
//! so the *provenance* of the row — which job wrote it — is unproven: `profile.get("job") is None` passes
//! whenever no `job` is given. This module keeps that inherited behaviour for the ledger-append door but
//! classifies the result as [`Provenance::Unbound`], and only a [`Provenance::Bound`] receipt (every shard
//! names its job, and the profile names that same job) is land-grade. A caller that leaves the job identity
//! out still imports; it cannot qualify.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::json::{decode_strict, encode, StrictDecodeError};

// ------------------------------------------------------------------------------------------------ verdicts

/// A gate's outcome, three ways. `Unknown` never shares a value with `Failed`: a gate that could not be
/// evaluated (no exit status, unreadable evidence, a stopped job) must not read as a red gate, and must
/// never read as a pass either (`fabd/gatereceipt.py:228` `exit_result`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Passed,
    Failed,
    Unknown(String),
}

impl Verdict {
    pub fn is_passed(&self) -> bool {
        matches!(self, Verdict::Passed)
    }
}

/// The provenance of one piece of evidence, four ways. `Absent` (not there), `Unreadable` (there but cannot
/// be decoded), `Untrusted` (decoded but fails an identity), and `Trusted` (verified) are distinct: a
/// missing file is not a forged one, and neither is a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Evidence<T> {
    Trusted(T),
    Untrusted(String),
    Absent,
    Unreadable(String),
}

impl<T> Evidence<T> {
    /// The trusted value, if this evidence is Trusted. Used by callers reading an already-decided artifact.
    pub fn trusted(&self) -> Option<&T> {
        match self {
            Evidence::Trusted(value) => Some(value),
            _ => None,
        }
    }
}

/// gen3's status word to a verdict: `OK` is a pass, anything else that a run reached is a failure, and an
/// unread status is `Unknown` (`fabd/gatereceipt.py:228`).
pub fn classify_status(status: &str) -> Verdict {
    match status {
        "OK" => Verdict::Passed,
        "FAILED" => Verdict::Failed,
        _ => Verdict::Unknown(format!("status {status:?} is neither OK nor FAILED")),
    }
}

/// A declared command's exit status as its verdict: no status is `Unknown`, not `Failed`
/// (`fabd/gatereceipt.py:228` `exit_result`: `rc is None` -> `UNKNOWN`).
pub fn verdict_from_exit(rc: Option<i32>) -> Verdict {
    match rc {
        Some(0) => Verdict::Passed,
        Some(_) => Verdict::Failed,
        None => Verdict::Unknown("the declared command never exited; there is no exit status to read".into()),
    }
}

// ------------------------------------------------------------------------------------------------ declaration

/// A loosely-typed value from a declaration file, so a shape error is a refusal and never a panic. This is
/// not a general JSON value: only what `validate` reads is modelled (`fabd/gateread.py:80`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclValue {
    Str(String),
    Int(i64),
    Array(Vec<DeclValue>),
    Bool(bool),
    Null,
}

pub type DeclMap = BTreeMap<String, DeclValue>;

/// Where a declaration was read (`fabd/gateread.py:161` "registry", `:170` "repo").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanSource {
    Registry,
    Repo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Exit,
    Unittest,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Exit => "exit",
            Protocol::Unittest => "unittest",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompilerUse {
    None,
    Rust,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShardsDecl {
    /// An integer of 2 or more (`fabd/gateread.py:110`).
    Count(u32),
    /// The `gate.shards_auto` setting (`fabd/gateread.py:26`).
    Auto,
    /// One shard job per `FAB_NEEDS` group (`fabd/gateread.py:29`).
    Needs,
}

/// The resolved declaration a gate would run (`fabd/gateread.py:96`). `baseline_sha` is filled by [`pin`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub source: PlanSource,
    pub project: Option<String>,
    pub argv: Vec<String>,
    pub protocol: Protocol,
    pub baseline_ref: Option<String>,
    pub baseline_sha: Option<String>,
    pub compiler_use: Option<CompilerUse>,
    pub shards: Option<ShardsDecl>,
    /// The list form of `shards`: the named shards whose receipts stand for a tree by their inputs (gate_shards.rs). The
    /// caller that reads the raw declaration fills it; `validate` reads only the word forms.
    pub named_shards: Vec<crate::gate_shards::NamedShard>,
    pub cores: Option<String>,
    pub min_core_speed: Option<String>,
}

/// Why a declared block cannot become a `Plan`. One variant per `validate` refusal branch
/// (`fabd/gateread.py:80-128`); the exact gen3 sentence is in each test that exercises it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclareRefusal {
    NotObject,
    Command,
    Protocol,
    Prep,
    Baseline,
    CompilerUse,
    Shards,
    Cores,
    MinCoreSpeed,
}

/// A literal full git ref, never options, refspecs or revision syntax (`fabd/gateread.py:72` `full_ref`).
pub fn full_ref(reference: &str) -> bool {
    if !reference.starts_with("refs/") {
        return false;
    }
    if reference.bytes().any(|b| {
        b <= 0x20 || b == 0x7f || b"~^:?*[\\".contains(&b)
    }) {
        return false;
    }
    if reference.contains("..") || reference.contains("@{") {
        return false;
    }
    reference
        .split('/')
        .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with('.') && !part.ends_with(".lock"))
}

/// `MIN:MAX` cores with `MIN <= MAX`, or a bare `N`, `N` starting 1-9 (`fabd/gateread.py:118`).
fn cores_ok(cores: &str) -> bool {
    let numeric = |s: &str| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && !s.starts_with('0')
            && s.parse::<u128>().is_ok()
    };
    match cores.split_once(':') {
        None => numeric(cores),
        Some((min, max)) => {
            if !numeric(min) || !numeric(max) {
                return false;
            }
            match (min.parse::<u128>(), max.parse::<u128>()) {
                (Ok(min), Ok(max)) => min <= max,
                _ => false,
            }
        }
    }
}

/// A string decimal in `(0, 1]`, as `fabd/gateread.py:125` reads it: `0?.digits` or `1(.0+)?`, and > 0.
fn speed_ok(speed: &str) -> bool {
    if let Some(rest) = speed.strip_prefix('1') {
        if rest.is_empty() {
            return true;
        }
        return match rest.strip_prefix('.') {
            Some(frac) => !frac.is_empty() && frac.bytes().all(|b| b == b'0'),
            None => false,
        };
    }
    let frac = match speed.strip_prefix("0.") {
        Some(frac) => frac,
        None => match speed.strip_prefix('.') {
            Some(frac) => frac,
            None => return false,
        },
    };
    !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && !frac.bytes().all(|b| b == b'0')
}

/// One declaration block to a `Plan`, judged the same whichever file it came from (`fabd/gateread.py:80`
/// `validate`). `project` is `None` for an unregistered checkout, as gen3 carries it.
pub fn validate(project: Option<&str>, declared: &DeclMap, source: PlanSource) -> Result<Plan, DeclareRefusal> {
    // `command` is an argv list, never a shell string: non-empty, every word a non-empty string with no NUL
    // (`fabd/gateread.py:86`).
    let command = match declared.get("command") {
        Some(DeclValue::Array(words))
            if !words.is_empty()
                && words.iter().all(|w| matches!(w, DeclValue::Str(s) if !s.is_empty() && !s.contains('\0'))) =>
        {
            words
                .iter()
                .map(|w| match w {
                    DeclValue::Str(s) => s.clone(),
                    _ => unreachable!("guarded above"),
                })
                .collect::<Vec<_>>()
        }
        _ => return Err(DeclareRefusal::Command),
    };
    // protocol defaults to exit; only `exit` and `unittest` read (`fabd/gateread.py:90`).
    let protocol = match declared.get("protocol") {
        None => Protocol::Exit,
        Some(DeclValue::Str(s)) if s == "exit" => Protocol::Exit,
        Some(DeclValue::Str(s)) if s == "unittest" => Protocol::Unittest,
        Some(_) => return Err(DeclareRefusal::Protocol),
    };
    // A `prep` step is refused whole; fold it into the command (`fabd/gateread.py:93`).
    if declared.contains_key("prep") {
        return Err(DeclareRefusal::Prep);
    }
    let mut plan = Plan {
        source,
        project: project.map(str::to_owned),
        argv: command,
        protocol,
        baseline_ref: None,
        baseline_sha: None,
        compiler_use: None,
        shards: None,
        named_shards: Vec::new(),
        cores: None,
        min_core_speed: None,
    };
    if let Some(value) = declared.get("baseline") {
        match value {
            DeclValue::Str(git_ref) if full_ref(git_ref) => plan.baseline_ref = Some(git_ref.clone()),
            _ => return Err(DeclareRefusal::Baseline),
        }
    }
    if let Some(value) = declared.get("compiler_use") {
        plan.compiler_use = Some(match value {
            DeclValue::Str(s) if s == "none" => CompilerUse::None,
            DeclValue::Str(s) if s == "rust" => CompilerUse::Rust,
            _ => return Err(DeclareRefusal::CompilerUse),
        });
    }
    if let Some(value) = declared.get("shards") {
        plan.shards = Some(match value {
            DeclValue::Str(s) if s == "auto" => ShardsDecl::Auto,
            DeclValue::Str(s) if s == "needs" => ShardsDecl::Needs,
            DeclValue::Int(n) if *n >= 2 => ShardsDecl::Count(*n as u32),
            _ => return Err(DeclareRefusal::Shards),
        });
    }
    if let Some(value) = declared.get("cores") {
        match value {
            DeclValue::Str(s) if cores_ok(s) => plan.cores = Some(s.clone()),
            _ => return Err(DeclareRefusal::Cores),
        }
    }
    if let Some(value) = declared.get("min_core_speed") {
        match value {
            DeclValue::Str(s) if speed_ok(s) => plan.min_core_speed = Some(s.clone()),
            _ => return Err(DeclareRefusal::MinCoreSpeed),
        }
    }
    Ok(plan)
}

/// A checkout's clean-candidate state, read by the caller (`fabd/gatereceipt.py:214` `tree_state`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeState {
    pub head: Option<String>,
    pub tree: Option<String>,
    pub dirty: bool,
}

impl TreeState {
    /// A clean, readable candidate: a readable head and a tree that is not dirty (`fabd/gateread.py:186`
    /// `dirty or not head`). The tree id need not be present: gen3 only gates on a head existing and the tree clean.
    pub fn is_clean_candidate(&self) -> bool {
        self.head.is_some() && !self.dirty
    }
}

/// Why a declared baseline cannot be pinned (`fabd/gateread.py:179` `pin`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinRefusal {
    /// The ref did not resolve to a full 40-hex commit in the caller's checkout.
    BaselineUnreadable,
    /// The candidate is dirty or unreadable, so the baseline cannot be appended to a receipt that binds it.
    CandidateNotClean,
}

/// The full 40-hex commit grammar `pin` requires of a resolved ref (`fabd/gateread.py:186` `SHA`).
pub fn is_full_commit_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Resolve the declared baseline into the argv. The caller resolves the ref through git and passes the sha
/// (or `None` when git could not read it); the decision is here (`fabd/gateread.py:179`).
pub fn pin(mut plan: Plan, resolved_baseline: Option<&str>, state: &TreeState) -> Result<Plan, PinRefusal> {
    if plan.baseline_ref.is_none() {
        return Ok(plan);
    }
    let sha = resolved_baseline.filter(|s| is_full_commit_sha(s)).ok_or(PinRefusal::BaselineUnreadable)?;
    if !state.is_clean_candidate() {
        return Err(PinRefusal::CandidateNotClean);
    }
    plan.argv.push(sha.to_owned());
    plan.baseline_sha = Some(sha.to_owned());
    Ok(plan)
}

// ------------------------------------------------------------------------------------------------ shard plan

/// Why a declaration's `shards` cannot become a count (`fabd/gate.py:835` `shard_count`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShardCountRefusal {
    /// No `shards` word, or the word is `needs` (whose count comes from the need groups, not here).
    NotCounted,
    /// A count outside 2..=`max`.
    OutOfRange { declared: u32, max: u32 },
}

/// The shard jobs a declaration asks for: `auto` is the setting, an integer is itself, within 2..=`max`
/// (`fabd/gate.py:837-844`).
pub fn shard_count(shards: Option<ShardsDecl>, auto: u32, max: u32) -> Result<u32, ShardCountRefusal> {
    let n = match shards {
        None | Some(ShardsDecl::Needs) => return Err(ShardCountRefusal::NotCounted),
        Some(ShardsDecl::Auto) => auto,
        Some(ShardsDecl::Count(n)) => n,
    };
    if !(2..=max).contains(&n) {
        return Err(ShardCountRefusal::OutOfRange { declared: n, max });
    }
    Ok(n)
}

/// How a gate runs (`fabd/gate.py:1215` `run_sharded`, `:1609` `run_whole`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    Whole,
    Sharded { of: u32 },
}

/// Why a `shards: "needs"` gate cannot fan out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunModeRefusal {
    /// A `needs` gate needs the guarded runner's whole suite; the caller found no need groups to slice.
    NoNeedsGroups,
    Shards(ShardCountRefusal),
}

/// Choose whole-versus-sharded (`fabd/gate.py:1214-1219`). A declaration with no `shards` runs one job as before; a
/// `needs` declaration with a single need group is no fanout, so it runs whole too (`:1224`). `needs_groups` is the
/// caller's module->needs map result and is read only when `shards` is `needs`.
pub fn run_mode(
    plan: &Plan,
    needs_groups: Option<usize>,
    auto: u32,
    max: u32,
) -> Result<RunMode, RunModeRefusal> {
    match plan.shards {
        None => Ok(RunMode::Whole),
        Some(ShardsDecl::Needs) => match needs_groups {
            Some(n) if n >= 2 => Ok(RunMode::Sharded { of: n as u32 }),
            Some(_) => Ok(RunMode::Whole),
            None => Err(RunModeRefusal::NoNeedsGroups),
        },
        other => shard_count(other, auto, max).map(|of| RunMode::Sharded { of }).map_err(RunModeRefusal::Shards),
    }
}

// ------------------------------------------------------------------------------------------------ argv reading

/// What `_unittest_words` reads from a declared command (`fabd/gate.py:432`). The three discover words carry
/// gen3's defaults (`.` / `test*.py` / none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnittestWords {
    pub discover: bool,
    pub start: String,
    pub pattern: String,
    pub top: Option<String>,
    pub named: Vec<String>,
    /// True for the tree's own guarded runner, `PY -m tests ...` (`fabd/gate.py:440`).
    pub guarded: bool,
}

/// The reading of a declared command: not a unittest line at all, or the words it names
/// (`fabd/gate.py:432`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgvRead {
    NotUnittest,
    Unittest(UnittestWords),
}

/// A command line the gate cannot place. It refuses whole rather than ask fewer needs than its run declares
/// (`fabd/gate.py:436`), so this is an error, never a silent empty reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgvRefusal(pub String);

const PYTHON_VALUED: [&str; 3] = ["-X", "-W", "--check-hash-based-pycs"];
const PYTHON_FLAGS: [&str; 16] =
    ["-B", "-b", "-bb", "-d", "-E", "-I", "-O", "-OO", "-P", "-q", "-R", "-s", "-S", "-u", "-v", "-x"];
const UNITTEST_FLAGS: [&str; 13] =
    ["-h", "--help", "-v", "--verbose", "-q", "--quiet", "--locals", "-f", "--failfast", "-c", "--catch", "-b", "--buffer"];
const GUARDED_RUNNER: &str = "tests";
const GUARDED_WHOLE: &str = "--all";
const GUARDED_FROM: &str = "--modules-from";

/// A unittest option that takes a value, to its canonical short key (`fabd/gate.py:416`).
fn unittest_valued(name: &str) -> Option<&'static str> {
    match name {
        "-s" | "--start-directory" => Some("-s"),
        "-p" | "--pattern" => Some("-p"),
        "-t" | "--top-level-directory" => Some("-t"),
        "-k" | "--durations" => Some("-k"),
        _ => None,
    }
}

/// Read a declared command as a unittest (or guarded-runner) line (`fabd/gate.py:432` `_unittest_words`).
/// `Ok(NotUnittest)` for any other command; `Err` for a word the reading cannot place.
pub fn read_unittest_words(argv: &[String]) -> Result<ArgvRead, ArgvRefusal> {
    let Some(rest) = argv.get(1..) else {
        return Ok(ArgvRead::NotUnittest);
    };
    let mut at = 0;
    while at < rest.len() && rest[at] != "-m" {
        let word = &rest[at];
        if PYTHON_VALUED.contains(&word.as_str()) {
            at += 2;
        } else if PYTHON_FLAGS.contains(&word.as_str())
            || ((word.starts_with("-X") || word.starts_with("-W")) && word.len() > 2)
        {
            at += 1;
        } else {
            return Ok(ArgvRead::NotUnittest);
        }
    }
    let runner = rest.get(at + 1).map(String::as_str);
    let (guarded, mut tail) = match runner {
        Some("unittest") => (false, rest.get(at + 2..).unwrap_or(&[]).to_vec()),
        Some(GUARDED_RUNNER) => (true, rest.get(at + 2..).unwrap_or(&[]).to_vec()),
        _ => return Ok(ArgvRead::NotUnittest),
    };
    if guarded && tail.iter().any(|w| w == GUARDED_FROM) {
        return Err(ArgvRefusal(format!("{GUARDED_FROM} reads its modules from the job's own DATA, which a gate does not ship")));
    }
    if guarded {
        tail.retain(|w| w != GUARDED_WHOLE);
    }
    let discover = tail.first().is_some_and(|w| w.eq_ignore_ascii_case("discover"));
    if discover {
        tail.remove(0);
    }
    let mut start = ".".to_owned();
    let mut pattern = "test*.py".to_owned();
    let mut top: Option<String> = None;
    if guarded && !discover {
        start = GUARDED_RUNNER.to_owned();
        top = Some(".".to_owned());
    }
    let mut positional: Vec<String> = Vec::new();
    let mut queue = tail;
    while !queue.is_empty() {
        let word = queue.remove(0);
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (word.clone(), None),
        };
        if let Some(key) = unittest_valued(&name) {
            let value = match (inline, name.starts_with("--")) {
                (Some(value), true) => value,
                (None, true) => {
                    if queue.is_empty() {
                        return Err(ArgvRefusal(format!("{word} takes a value")));
                    }
                    queue.remove(0)
                }
                _ => {
                    // Short option, value may be glued (`-stests`) or the next word.
                    let glued = word.get(2..).unwrap_or("");
                    if !glued.is_empty() {
                        glued.to_owned()
                    } else if !queue.is_empty() {
                        queue.remove(0)
                    } else {
                        return Err(ArgvRefusal(format!("{word} takes a value")));
                    }
                }
            };
            match key {
                "-s" => start = value,
                "-p" => pattern = value,
                "-t" => top = Some(value),
                _ => {}
            }
        } else if UNITTEST_FLAGS.contains(&word.as_str()) {
            continue;
        } else if word.starts_with('-') {
            return Err(ArgvRefusal(format!("{word:?} is no unittest option this gate can read its run from")));
        } else {
            positional.push(word);
        }
    }
    if discover || positional.is_empty() {
        if positional.len() > 3 {
            return Err(ArgvRefusal(format!("unittest discover takes at most three positionals, not {positional:?}")));
        }
        for (key, value) in ["-s", "-p", "-t"].into_iter().zip(positional) {
            match key {
                "-s" => start = value,
                "-p" => pattern = value,
                _ => top = Some(value),
            }
        }
        Ok(ArgvRead::Unittest(UnittestWords { discover: true, start, pattern, top, named: Vec::new(), guarded }))
    } else {
        Ok(ArgvRead::Unittest(UnittestWords { discover: false, start, pattern, top, named: positional, guarded }))
    }
}

// ------------------------------------------------------------------------------------------------ needs

/// `KIND=VALUE`, the word a shard carries (`fabd/gatereceipt.py:95` `NEEDS_WORD`).
pub fn needs_word_ok(word: &str) -> bool {
    let Some((kind, value)) = word.split_once('=') else {
        return false;
    };
    !kind.is_empty()
        && kind.starts_with(|c: char| c.is_ascii_lowercase())
        && kind.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && (1..=200).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NeedRefusal {
    BadWord { module: String, word: String },
}

/// The sorted distinct `FAB_NEEDS` tuples a declared command's modules declare; modules declaring none form
/// the empty group (`fabd/gate.py:565` `need_groups`). Each need must be a `KIND=VALUE` word (`:591`).
pub fn need_groups(modules: &BTreeMap<String, Vec<String>>) -> Result<Vec<Vec<String>>, NeedRefusal> {
    let mut groups: BTreeSet<Vec<String>> = BTreeSet::new();
    for (module, needs) in modules {
        for need in needs {
            if !needs_word_ok(need) {
                return Err(NeedRefusal::BadWord { module: module.clone(), word: need.clone() });
            }
        }
        groups.insert(needs.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect());
    }
    Ok(groups.into_iter().collect())
}

// ------------------------------------------------------------------------------------------------ inventory

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InventoryRefusal {
    NotUtf8Json,
    NotNonEmptyStringArray,
    Unsorted,
    NotCanonical,
}

/// The inventory's bytes as one canonical encoding of a nonempty, sorted, duplicate-free array of strings
/// (`fabd/gate.py:847` `canonical_inventory`). Equal bytes are the one test of equal inventories. The four
/// refusals mirror gen3's: "not UTF-8 JSON" is distinct from "JSON but not a nonempty string array", because a
/// decode failure and a shape failure must never share a value.
pub fn canonical_inventory(raw: &[u8]) -> Result<Vec<String>, InventoryRefusal> {
    // fleetd_infra::json, never a parser of our own (checks: infra-only json). A repeated object member is still
    // JSON to gen3's json.loads, so it is a shape refusal there, not a decode one.
    let value = decode_strict(raw).map_err(|error| match error {
        StrictDecodeError::DuplicateMember => InventoryRefusal::NotNonEmptyStringArray,
        StrictDecodeError::Json(_) => InventoryRefusal::NotUtf8Json,
    })?;
    let items = value.as_array().ok_or(InventoryRefusal::NotNonEmptyStringArray)?;
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str().ok_or(InventoryRefusal::NotNonEmptyStringArray)?;
        ids.push(text.to_owned());
    }
    if ids.is_empty() || ids.iter().any(String::is_empty) {
        return Err(InventoryRefusal::NotNonEmptyStringArray);
    }
    let sorted: Vec<String> = ids.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect();
    if sorted != ids || sorted.len() != ids.len() {
        return Err(InventoryRefusal::Unsorted);
    }
    // Python's json.dumps(ids, ensure_ascii=False, separators=(",",":")) is serde_json's compact form: no spaces,
    // non-ASCII kept raw, only `"` `\` and control characters escaped.
    if encode(&ids).ok().as_deref() != Some(raw) {
        return Err(InventoryRefusal::NotCanonical);
    }
    Ok(ids)
}

// ------------------------------------------------------------------------------------------------ job identity

/// Whether `bound`, the job a shard names, is `job`. The node writes its `FAB_ID` (the effect key,
/// `fabd-<prefix>-<hex>`) while the client holds `job_<hex>`; either spelling of this job binds it, any other
/// job does not (`fabd/gate.py:883` `names_job`).
pub fn names_job(bound: &str, job: &str) -> bool {
    let Some(hex) = job.strip_prefix("job_") else {
        return false;
    };
    if bound == job {
        return true;
    }
    let Some(rest) = bound.strip_prefix("fabd-") else {
        return false;
    };
    let Some((prefix, tail)) = rest.split_once('-') else {
        return false;
    };
    (1..=8).contains(&prefix.len())
        && prefix.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && tail == hex
}

// ------------------------------------------------------------------------------------------------ import door

/// The block a receipt binds: the declared command as it ran, where it came from and how its verdict is read
/// (`fabd/gateread.py:196` `suite_command`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuiteCommand {
    pub source: String,
    pub argv: Vec<String>,
    pub protocol: String,
    pub project: Option<String>,
}

/// A fetched receipt's binding facts the import door checks (`fabd/gate.py:310` `check`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiptBinding {
    pub tree: String,
    pub head: String,
    pub suite_command: SuiteCommand,
}

/// What this call shipped: the tree and head the hub sent, and the command it resolved (`fabd/gate.py:321`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    pub tree: String,
    pub tip: String,
    pub suite_command: SuiteCommand,
}

/// A job's home profile (`fabd/gatereceipt.py:327`): the isolation word and the job it names, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeProfile {
    pub profile: String,
    pub job: Option<String>,
}

/// Whether the imported row's provenance is proven. gen3's `check` (`fabd/gate.py:330`) only requires
/// `profile.get("job") is not None` when the caller passes a `job`; a caller that passes none imports an
/// artifact whose producing job it never proved. This module classifies that case as `Unbound` so the same
/// ledger-append door cannot be read as land authority.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Provenance {
    /// The caller expected `job`, and the profile names that same job (either spelling).
    Bound(String),
    /// The caller named no expected job, or the profile names none: the row's producer is unproven.
    Unbound,
}

/// An imported receipt. Only a [`Provenance::Bound`] one is land-grade: the ledger-append door accepts the
/// `Unbound` case, but a land must not (`fabd/gate.py:330`; see the module doc's one line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedReceipt {
    provenance: Provenance,
}

impl ImportedReceipt {
    pub fn provenance(&self) -> &Provenance {
        &self.provenance
    }

    /// Land authority requires the job identity to be proven. `Unbound` is an imported artifact, never a
    /// qualified one.
    pub fn is_land_grade(&self) -> bool {
        matches!(self.provenance, Provenance::Bound(_))
    }
}

/// Why a fetched artifact is not this call's (`fabd/gate.py:310-332`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportRefusal {
    /// The declared command names no project, so the row could never be attributed (`fabd/gate.py:314`).
    NoProject,
    /// The receipt ran another tree or head than this call shipped (`:321`).
    TreeOrHead,
    /// The receipt binds a different declared command than this call resolved (`:324`).
    SuiteCommand,
    /// The job's home profile is not `isolated-v1` (`:327`).
    ProfileNotIsolated,
    /// A `job` was named but the profile names none (`:330`).
    ProfileNoJob,
    /// A `job` was named and the profile names a different job: the artifact is another job's.
    ProfileOtherJob,
}

/// Check a fetched receipt against this call (`fabd/gate.py:310` `check`), and classify its provenance so a
/// caller cannot mistake "imported" for "qualified". The stricter job match is this module's cure for the
/// door's optional-job hole: gen3 accepts a wrong job when none is expected; this refuses it when one is.
pub fn import_check(
    row: &ReceiptBinding,
    want: Option<&Want>,
    profile: &HomeProfile,
    job: Option<&str>,
) -> Result<ImportedReceipt, ImportRefusal> {
    // The isolation and job checks are gen3's `check` (`fabd/gate.py:327`); see `import_isolated`.
    match &row.suite_command.project {
        Some(project) if !project.is_empty() => {}
        _ => return Err(ImportRefusal::NoProject),
    }
    if let Some(want) = want {
        if row.tree != want.tree || row.head != want.tip {
            return Err(ImportRefusal::TreeOrHead);
        }
        if row.suite_command != want.suite_command {
            return Err(ImportRefusal::SuiteCommand);
        }
    }
    if profile.profile != "isolated-v1" {
        return Err(ImportRefusal::ProfileNotIsolated);
    }
    let provenance = match job {
        None => Provenance::Unbound,
        Some(expected) => match &profile.job {
            None => return Err(ImportRefusal::ProfileNoJob),
            Some(named) if names_job(named, expected) => Provenance::Bound(expected.to_owned()),
            Some(_) => return Err(ImportRefusal::ProfileOtherJob),
        },
    };
    Ok(ImportedReceipt { provenance })
}

// ------------------------------------------------------------------------------------------------ union

/// A held-back module block (`fabd/gatereceipt.py:820`): modules whose needs this caller holds no grant for,
/// reported UNRUN rather than run. `UNRUN_KEEP` caps the named list; the counts are always whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unrun {
    pub needs: Vec<String>,
    pub modules: i64,
    pub tests: i64,
    pub held: Vec<String>,
}

/// One `unrun` block of several, as a sharded gate's union (`fabd/gatereceipt.py:837` `merge_unrun`).
pub fn merge_unrun(blocks: &[Unrun]) -> Option<Unrun> {
    if blocks.is_empty() {
        return None;
    }
    const KEEP: usize = 50;
    let held: Vec<String> = blocks.iter().flat_map(|b| b.held.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
    let needs: Vec<String> = blocks.iter().flat_map(|b| b.needs.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
    let mut held = held;
    held.truncate(KEEP);
    Some(Unrun {
        needs,
        modules: blocks.iter().map(|b| b.modules).sum(),
        tests: blocks.iter().map(|b| b.tests).sum(),
        held,
    })
}

/// The one human line a held-back union prints (`fabd/gatereceipt.py:845` `unrun_text`).
pub fn unrun_text(block: &Unrun) -> String {
    format!(
        "UNRUN {} module(s), {} test(s) held back, not run: this gate's caller holds no grant for {}",
        block.modules,
        block.tests,
        block.needs.join(",")
    )
}

/// A shard's own receipt row, already decoded and content-identified by the receipt codec (border 2: the gate
/// never recomputes `receipt_id`). `computed_id` is the codec's recomputation; union refuses when it disagrees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardRow {
    pub event: String,
    pub version: i64,
    pub id: String,
    pub computed_id: Option<String>,
    pub tree: String,
    pub head: String,
    pub suite_command: SuiteCommand,
    pub argv: Vec<String>,
    pub shard: Option<ShardBlock>,
    pub dirty: Option<bool>,
    pub dirty_after: Option<bool>,
    pub head_after: Option<String>,
    pub tree_after: Option<String>,
    pub status: String,
    pub rc: Option<i64>,
    pub ran: Option<i64>,
    pub skipped: Option<i64>,
    pub failures_unreadable: bool,
    pub unrun: Option<Unrun>,
    pub node: Option<String>,
}

/// The receipt's binding of what the shard's command wrote (`fabd/gatereceipt.py:791` `shard_block`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardBlock {
    pub nonce: String,
    pub index: u32,
    pub of: u32,
    pub attempt: String,
    pub job: String,
    pub report_sha256: Option<String>,
    pub inventory_sha256: Option<String>,
}

/// A shard's report, the file its command writes at this tree and config (`fabd/gate.py:59`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardReport {
    pub nonce: String,
    pub index: u32,
    pub of: u32,
    pub attempt: String,
    pub inventory_sha256: String,
    pub covered: Vec<String>,
    pub complete: bool,
    pub status: i64,
}

/// What one accepted shard attempt brought back (`fabd/gate.py:897`): the codec's decoded row, the raw report
/// bytes it hashed, the raw inventory bytes, and the profile. Each is [`Evidence`] so a missing artifact, a
/// forged one and a decoded one are distinct.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShardEvidence {
    pub attempt: String,
    pub job: String,
    pub row: Evidence<ShardRow>,
    pub report: Evidence<ShardReport>,
    pub report_bytes: Evidence<Vec<u8>>,
    pub inventory: Evidence<Vec<u8>>,
    pub profile: Evidence<HomeProfile>,
}

/// Why one shard fails closed (`fabd/gate.py:913-983`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShardRefusal {
    RowAbsent,
    RowUnreadable(String),
    RowUntrusted(String),
    ProfileAbsent,
    ProfileUnreadable(String),
    ProfileUntrusted(String),
    ReportAbsent,
    ReportUnreadable(String),
    ReportUntrusted(String),
    InventoryAbsent,
    InventoryUnreadable(String),
    InventoryUntrusted(String),
    NotShardReceipt,
    IdNotRecomputing,
    TreeMismatch,
    CommandMismatch,
    Replay,
    StaleAttempt,
    WrongIndex,
    DirtyAroundRun,
    ProfileNotIsolated,
    NotGreen,
    ReportNotHashed,
    InventoryNotHashed,
    ReportFieldMismatch,
    InventoryDiffers,
    NotComplete,
    ReportStatus,
    BadCovered,
    UnknownCovered,
    DuplicateCovered,
}

/// Why a sharded gate may not mint its union (`fabd/gate.py:894`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnionRefusal {
    /// The accepted shards are not exactly 1..=n (`fabd/gate.py:904`).
    MissingIndex { accepted: Vec<u32>, of: u32 },
    Shard { index: u32, of: u32, job: String, attempt: String, why: ShardRefusal },
    /// Some inventory id no shard covered (`fabd/gate.py:984`).
    Omitted { total: usize, first: String },
    /// The union receipt would exceed the ledger's event cap (`fabd/gate.py:1007`).
    OverEventCap,
}

/// One shard's line in the union (`fabd/gate.py:982`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnionEntry {
    pub index: u32,
    pub attempt: String,
    pub job: String,
    pub node: Option<String>,
    pub receipt: String,
    pub covered: usize,
}

/// The union decision: the accepted shards covered the whole inventory disjointly, each green
/// (`fabd/gate.py:992`). This is a decision, not a wire row: the receipt codec mints its `id` and bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Union {
    pub of: u32,
    pub nonce: String,
    pub inventory_count: usize,
    pub inventory_sha256: String,
    pub entries: Vec<UnionEntry>,
    pub ran: Option<i64>,
    pub skipped: Option<i64>,
    pub failures_unreadable: bool,
    pub unrun: Option<Unrun>,
}

impl Union {
    /// A union binds every shard's job and every profile names that same job, so its provenance is proven by
    /// construction: a caller cannot leave the binding out and still get here. This is the gate's answer to
    /// "what can be left out".
    pub fn is_land_grade(&self) -> bool {
        !self.entries.is_empty() && self.entries.iter().all(|entry| !entry.job.is_empty())
    }
}

/// `eventledger.MAX_EVENT_BYTES` (`fabd/gatereceipt.py:47`): the cap every writer of the ledger weighs its own
/// row against. A union past it is refused, never published (`fabd/gate.py:1007`).
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

/// Encode one receipt row to its exact ledger bytes: `json.dumps(row, sort_keys=True, separators=(",",":"),
/// ensure_ascii=False) + "\n"` (`fabd/gatereceipt.py:170-176`). `fleetd_infra::json::encode` is `serde_json`'s
/// compact form (this workspace carries no `preserve_order`, so keys sort and non-ASCII is raw — gen3's `_dump`);
/// this adds the one trailing newline gen3 appends, so a length taken here is the ledger's event length.
pub fn encode_event(row: &serde_json::Value) -> Result<Vec<u8>, fleetd_infra::json::Error> {
    let mut bytes = encode(row)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Whether a receipt row fits the ledger's event cap, newline included (`fabd/gatereceipt.py:177` `fits`). An
/// encode failure is `Err`, never a silent `false`: an unencodable row is unjudgeable, and the union must not
/// read that as "fits" or as "too big".
pub fn fits_event(row: &serde_json::Value) -> Result<bool, fleetd_infra::json::Error> {
    Ok(encode_event(row)?.len() <= MAX_EVENT_BYTES)
}

/// The live environment facts a union row carries, which the pure gate decision must not read for itself
/// (`fabd/gatereceipt.py:185-199` `interpreter`/`host`, `fleetd/pk.py:89` `now_ts`). gen5's split keeps the
/// decision here and the reads in the caller, which composes them (a test, `fab gate` once the run driver lands).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UnionFacts {
    /// `pk.now_ts()` (`fabd/gate.py:993`): the receipt's clock, a `{s,n}` wall time (or `Null` when unread).
    pub(crate) ts: serde_json::Value,
    /// `receipt.interpreter()` (`:997`): `{name, version, language, executable}` or `Null`.
    pub(crate) interpreter: serde_json::Value,
    /// `receipt.host()` (`:997`): `{node, system, release, id}` or `Null`.
    pub(crate) host: serde_json::Value,
    /// The gate label, if this run has one (`:995` `label`).
    pub(crate) label: Option<String>,
    /// The whole gate's wall seconds, if this run measured one (`:995` `wall`).
    pub(crate) wall: Option<f64>,
}

/// The live union receipt row gen3 assembles just before the cap check (`fabd/gate.py:992-1006`), member for
/// member. This is the row whose encoded length the event cap weighs; it is a decision, not the wire row the
/// ledger stores, because the receipt codec (border 2, the sibling `receipt` module) owns the content `id`
/// (`receipt_id`) and the ledger append. The cap is a length, and every member but the codec's `id` is here, so
/// the length this returns is the real row's to within the `id` field the codec adds.
fn union_row(want: &Want, nonce: &str, union: &Union, facts: &UnionFacts) -> serde_json::Value {
    // The exact sentence gate.py:995-996 (or :1003 when modules were held back) writes.
    let detail = format!(
        "{n} shard jobs covered all {count} inventory ids disjointly, each green; the union binds each shard's \
         receipt{}",
        union
            .unrun
            .as_ref()
            .map(|block| format!("; {}", unrun_text(block)))
            .unwrap_or_default(),
        n = union.of,
        count = union.inventory_count,
    );
    let shards: Vec<serde_json::Value> = union
        .entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "index": entry.index,
                "attempt": entry.attempt,
                "job": entry.job,
                "host": entry.node,
                "receipt": entry.receipt,
                "covered": entry.covered,
            })
        })
        .collect();
    serde_json::json!({
        "v": 12,
        "event": "gate",
        "ts": facts.ts,
        "repo_id": want.tree,
        "head": want.tip,
        "tree": want.tree,
        "dirty": false,
        "head_after": want.tip,
        "tree_after": want.tree,
        "dirty_after": false,
        "interpreter": facts.interpreter,
        "host": facts.host,
        "argv": want.suite_command.argv,
        "suite": true,
        "label": facts.label,
        "rc": 0,
        "wall": facts.wall,
        "suite_command": {
            "source": want.suite_command.source,
            "argv": want.suite_command.argv,
            "protocol": want.suite_command.protocol,
            "project": want.suite_command.project,
        },
        "status": "OK",
        "ran": union.ran,
        "skipped": union.skipped,
        "detail": detail,
        "elapsed": serde_json::Value::Null,
        "failures_unreadable": union.failures_unreadable,
        "failures": [],
        "base_check": serde_json::Value::Null,
        "union": {
            "v": 1,
            "nonce": nonce,
            "of": union.of,
            "inventory_sha256": union.inventory_sha256,
            "inventory_count": union.inventory_count,
            "shards": shards,
        },
    })
}

/// Mint one union receipt row, refusing `UnionRefusal::OverEventCap` when it would not fit the ledger's 64 KiB
/// event cap (`fabd/gate.py:1007`). This is the cap's home: gen3 builds the whole row, sets its `id`, then
/// `if not receipt.fits(row)` refuses. `union_receipt` is the admission decision that came before it; a caller
/// runs that first, then asks for the row here. The codec's `id` (border 2) rides on the returned row by the
/// caller who mints the receipt; this returns the row the cap was weighed on, so the caller appends exactly the
/// bytes that were checked (plus the id, whose ~50-byte addition a caller near the cap today avoids by the bound
/// below). An encode failure is `OverEventCap`: an unencodable row is unjudgeable and is never published.
pub(crate) fn union_receipt_row(
    want: &Want,
    nonce: &str,
    union: &Union,
    facts: &UnionFacts,
) -> Result<serde_json::Value, UnionRefusal> {
    let row = union_row(want, nonce, union, facts);
    match fits_event(&row) {
        Ok(true) => Ok(row),
        Ok(false) => Err(UnionRefusal::OverEventCap),
        Err(_) => Err(UnionRefusal::OverEventCap),
    }
}

/// Mint one union receipt from the accepted shard attempts (`fabd/gate.py:894` `union_receipt`). Every branch
/// fails closed by name; nothing here is a pass unless the accepted shards cover the whole inventory disjointly,
/// each green, each binding this tree, command, nonce and accepted attempt.
pub fn union_receipt(
    want: &Want,
    nonce: &str,
    n: u32,
    shards: &BTreeMap<u32, ShardEvidence>,
) -> Result<Union, UnionRefusal> {
    let accepted: Vec<u32> = shards.keys().copied().collect();
    if accepted != (1..=n).collect::<Vec<u32>>() {
        return Err(UnionRefusal::MissingIndex { accepted, of: n });
    }
    let mut inventory: Option<BTreeSet<String>> = None;
    let mut inv_sha: Option<String> = None;
    let mut owner: BTreeMap<String, u32> = BTreeMap::new();
    let mut entries = Vec::new();
    let mut rans: Vec<Option<i64>> = Vec::new();
    let mut skips: Vec<Option<i64>> = Vec::new();
    let mut held = Vec::new();
    let mut failures_unreadable = false;

    for index in 1..=n {
        let got = &shards[&index];
        let no = |why: ShardRefusal| UnionRefusal::Shard {
            index,
            of: n,
            job: got.job.clone(),
            attempt: got.attempt.clone(),
            why,
        };
        let row = match &got.row {
            Evidence::Trusted(row) => row,
            Evidence::Absent => return Err(no(ShardRefusal::RowAbsent)),
            Evidence::Unreadable(why) => return Err(no(ShardRefusal::RowUnreadable(why.clone()))),
            Evidence::Untrusted(why) => return Err(no(ShardRefusal::RowUntrusted(why.clone()))),
        };
        if row.event != "gate-shard" || row.version != 13 {
            return Err(no(ShardRefusal::NotShardReceipt));
        }
        if row.computed_id.as_deref() != Some(row.id.as_str()) {
            return Err(no(ShardRefusal::IdNotRecomputing));
        }
        if row.tree != want.tree || row.head != want.tip {
            return Err(no(ShardRefusal::TreeMismatch));
        }
        if row.suite_command != want.suite_command || row.argv != want.suite_command.argv {
            return Err(no(ShardRefusal::CommandMismatch));
        }
        let Some(block) = &row.shard else {
            return Err(no(ShardRefusal::NotShardReceipt));
        };
        if block.nonce != nonce {
            return Err(no(ShardRefusal::Replay));
        }
        if block.attempt != got.attempt || !names_job(&block.job, &got.job) {
            return Err(no(ShardRefusal::StaleAttempt));
        }
        if block.index != index || block.of != n {
            return Err(no(ShardRefusal::WrongIndex));
        }
        if row.dirty != Some(false)
            || row.dirty_after != Some(false)
            || row.head_after.as_deref() != Some(row.head.as_str())
            || row.tree_after.as_deref() != Some(row.tree.as_str())
        {
            return Err(no(ShardRefusal::DirtyAroundRun));
        }
        let profile = match &got.profile {
            Evidence::Trusted(profile) => profile,
            Evidence::Absent => return Err(no(ShardRefusal::ProfileAbsent)),
            Evidence::Unreadable(why) => return Err(no(ShardRefusal::ProfileUnreadable(why.clone()))),
            Evidence::Untrusted(why) => return Err(no(ShardRefusal::ProfileUntrusted(why.clone()))),
        };
        if profile.profile != "isolated-v1"
            || !profile.job.as_deref().is_some_and(|job| names_job(job, &got.job))
        {
            return Err(no(ShardRefusal::ProfileNotIsolated));
        }
        if row.status != "OK" || row.rc != Some(0) {
            return Err(no(ShardRefusal::NotGreen));
        }
        let report_bytes = match &got.report_bytes {
            Evidence::Trusted(bytes) => bytes,
            Evidence::Absent => return Err(no(ShardRefusal::ReportAbsent)),
            Evidence::Unreadable(why) => return Err(no(ShardRefusal::ReportUnreadable(why.clone()))),
            Evidence::Untrusted(why) => return Err(no(ShardRefusal::ReportUntrusted(why.clone()))),
        };
        if block.report_sha256.as_deref() != Some(sha256_hex(report_bytes).as_str()) {
            return Err(no(ShardRefusal::ReportNotHashed));
        }
        let inventory_bytes = match &got.inventory {
            Evidence::Trusted(bytes) => bytes,
            Evidence::Absent => return Err(no(ShardRefusal::InventoryAbsent)),
            Evidence::Unreadable(why) => return Err(no(ShardRefusal::InventoryUnreadable(why.clone()))),
            Evidence::Untrusted(why) => return Err(no(ShardRefusal::InventoryUntrusted(why.clone()))),
        };
        let inv_hash = sha256_hex(inventory_bytes);
        if block.inventory_sha256.as_deref() != Some(inv_hash.as_str()) {
            return Err(no(ShardRefusal::InventoryNotHashed));
        }
        let report = match &got.report {
            Evidence::Trusted(report) => report,
            Evidence::Absent => return Err(no(ShardRefusal::ReportAbsent)),
            Evidence::Unreadable(why) => return Err(no(ShardRefusal::ReportUnreadable(why.clone()))),
            Evidence::Untrusted(why) => return Err(no(ShardRefusal::ReportUntrusted(why.clone()))),
        };
        if report.nonce != block.nonce
            || report.index != block.index
            || report.of != block.of
            || report.attempt != block.attempt
        {
            return Err(no(ShardRefusal::ReportFieldMismatch));
        }
        if report.inventory_sha256 != inv_hash {
            return Err(no(ShardRefusal::ReportFieldMismatch));
        }
        match &inv_sha {
            None => {
                let ids = canonical_inventory(inventory_bytes)
                    .map_err(|_| no(ShardRefusal::InventoryUnreadable("inventory is not canonical".into())))?;
                inventory = Some(ids.into_iter().collect());
                inv_sha = Some(inv_hash);
            }
            Some(sha) if sha != &inv_hash => return Err(no(ShardRefusal::InventoryDiffers)),
            Some(_) => {}
        }
        if !report.complete {
            return Err(no(ShardRefusal::NotComplete));
        }
        if report.status != 0 {
            return Err(no(ShardRefusal::ReportStatus));
        }
        let covered = &report.covered;
        if covered.is_empty() || covered.iter().any(String::is_empty) {
            return Err(no(ShardRefusal::BadCovered));
        }
        let distinct: BTreeSet<&String> = covered.iter().collect();
        if distinct.len() != covered.len() {
            return Err(no(ShardRefusal::BadCovered));
        }
        let known = inventory.as_ref().expect("set on the first shard");
        if covered.iter().any(|id| !known.contains(id)) {
            return Err(no(ShardRefusal::UnknownCovered));
        }
        for id in covered {
            if owner.insert(id.clone(), index).is_some() {
                return Err(no(ShardRefusal::DuplicateCovered));
            }
        }
        rans.push(row.ran);
        skips.push(row.skipped);
        failures_unreadable |= row.failures_unreadable;
        if let Some(unrun) = &row.unrun {
            held.push(unrun.clone());
        }
        entries.push(UnionEntry {
            index,
            attempt: got.attempt.clone(),
            job: got.job.clone(),
            node: row.node.clone(),
            receipt: row.id.clone(),
            covered: covered.len(),
        });
    }
    let inventory = inventory.expect("at least one shard set it");
    if let Some(first) = inventory.iter().find(|id| !owner.contains_key(*id)) {
        return Err(UnionRefusal::Omitted { total: inventory.len(), first: first.clone() });
    }
    let total = |values: &[Option<i64>]| {
        values.iter().all(Option::is_some).then(|| values.iter().filter_map(|v| *v).sum::<i64>())
    };
    let union = Union {
        of: n,
        nonce: nonce.to_owned(),
        inventory_count: inventory.len(),
        inventory_sha256: inv_sha.expect("set on the first shard"),
        entries,
        ran: total(&rans),
        skipped: total(&skips),
        failures_unreadable,
        unrun: merge_unrun(&held),
    };
    let _ = union_receipt_row(want, nonce, &union, &UnionFacts::default())?;
    Ok(union)
}

// ------------------------------------------------------------------------------------------------ output tail & mint

/// gen3 `fabd/gatereceipt.py` `DECLARED_OUTPUT_SOURCE`: an `exit` command's tail is its combined stdout and stderr.
pub const DECLARED_OUTPUT_SOURCE: &str = "declared-command-output";
/// gen3 `fabd/gatereceipt.py` `TAIL_FLOOR`: below this, a truncated tail is a shred and is not kept.
pub const TAIL_FLOOR: usize = 512;

/// Metadata accompanying a kept `stderr_tail` (`fabd/gatereceipt.py:307` `tail_end`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailMeta {
    pub total_bytes: u64,
    pub truncated: bool,
    pub source: Option<String>,
}

/// One parsed failure block from unittest output (`fabd/gatereceipt.py:248` `unittest_result`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnittestFailure {
    pub kind: String,
    pub test: String,
    pub traceback: String,
}

/// Parsed unittest footer + failure blocks (`fabd/gatereceipt.py:248` `unittest_result`).
#[derive(Clone, Debug, PartialEq)]
pub struct UnittestResult {
    pub verdict: Verdict,
    pub ran: Option<u64>,
    /// The footer's `Ran N tests in S s` seconds, read with the count (the receipt's `elapsed`).
    pub elapsed: Option<f64>,
    pub skipped: Option<u64>,
    pub detail: String,
    pub failures: Vec<UnittestFailure>,
    pub failures_unreadable: bool,
}

/// Result of reading a gate command's output under a declared protocol (`fabd/gatereceipt.py:919` `mint`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintOutput {
    pub verdict: Verdict,
    pub ran: Option<u64>,
    pub skipped: Option<u64>,
    pub detail: String,
    pub failures: Vec<UnittestFailure>,
    pub failures_unreadable: bool,
    pub stderr_tail: Option<String>,
    pub stderr_tail_meta: Option<TailMeta>,
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let ch = s[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn parse_count_after(detail: &str, key: &str) -> Option<u64> {
    let idx = detail.find(key)?;
    let rest = &detail[idx + key.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

/// gen3 `_RAN` (`^Ran (\d+) tests? in (\d+(?:\.\d+)?)s[ \t]*$`): the run count and its elapsed seconds.
fn parse_ran_line(line: &str) -> Option<(u64, f64)> {
    let rest = line.strip_prefix("Ran ")?;
    let (num, tail) = rest.split_once(' ')?;
    let ran: u64 = num.parse().ok()?;
    let after = tail.strip_prefix("tests in ").or_else(|| tail.strip_prefix("test in "))?;
    let secs = after.trim_end_matches([' ', '\t']).strip_suffix('s')?;
    let (whole, frac) = secs.split_once('.').unwrap_or((secs, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(whole) && digits(frac)).then(|| secs.parse().ok().map(|elapsed| (ran, elapsed))).flatten()
}

/// gen3 `fabd/gatereceipt.py:248` `unittest_result`: parses terminal `Ran N tests` + `OK`/`FAILED` footer
/// and every `===` / `FAIL:`|`ERROR:` / `---` failure block.
pub fn parse_unittest_output(raw: &str) -> UnittestResult {
    let out = strip_ansi(raw);
    let mut verdict = Verdict::Unknown(String::new());
    let mut ran = None;
    let mut elapsed = None;
    let mut skipped = None;
    let mut detail = String::new();
    let mut failures_unreadable = true;

    let lines: Vec<&str> = out.lines().collect();
    let last_non_empty = lines.iter().rposition(|l| !l.trim().is_empty());
    if let Some(sum_idx) = last_non_empty {
        let sum_line = lines[sum_idx].trim_end_matches([' ', '\t']);
        let parsed_sum = if sum_line == "OK" {
            Some((Verdict::Passed, String::new()))
        } else if let Some(inner) = sum_line.strip_prefix("OK (").and_then(|s| s.strip_suffix(')')) {
            Some((Verdict::Passed, inner.to_owned()))
        } else {
            sum_line
                .strip_prefix("FAILED (")
                .and_then(|s| s.strip_suffix(')'))
                .map(|inner| (Verdict::Failed, inner.to_owned()))
        };
        if let Some((v, det)) = parsed_sum {
            let prev_non_empty = (0..sum_idx).rev().find(|&i| !lines[i].trim().is_empty());
            if let Some((n, secs)) = prev_non_empty.and_then(|i| parse_ran_line(lines[i])) {
                verdict = v;
                ran = Some(n);
                elapsed = Some(secs);
                skipped = parse_count_after(&det, "skipped=");
                detail = det;
            } else {
                detail = format!(
                    "the summary says {} but the run count is unreadable or not its terminal footer",
                    if matches!(v, Verdict::Passed) { "OK" } else { "FAILED" }
                );
            }
        }
    }

    let eq70 = "=".repeat(70);
    let dash70 = "-".repeat(70);
    let mut block_starts = Vec::new();
    for i in 0..lines.len().saturating_sub(2) {
        if lines[i] == eq70 && lines[i + 2] == dash70 {
            if let Some(header) = lines[i + 1].strip_prefix("FAIL: ") {
                block_starts.push((i, "FAIL", header));
            } else if let Some(header) = lines[i + 1].strip_prefix("ERROR: ") {
                block_starts.push((i, "ERROR", header));
            }
        }
    }

    let mut failures = Vec::new();
    for (bi, &(start, kind, header)) in block_starts.iter().enumerate() {
        let end = if bi + 1 < block_starts.len() { block_starts[bi + 1].0 } else { lines.len() };
        let test = header
            .split_once(" (")
            .and_then(|(method, rest)| rest.split_once(')').map(|(w, _)| (method, w)))
            .map(|(method, where_)| {
                if where_.ends_with(&format!(".{method}")) {
                    where_.to_owned()
                } else {
                    format!("{where_}.{method}")
                }
            })
            .unwrap_or_else(|| header.to_owned());
        let mut body_lines = Vec::new();
        for &ln in &lines[(start + 3)..end] {
            let t = ln.trim();
            if !t.is_empty() && t.bytes().all(|b| b == b'-') {
                break;
            }
            if !t.is_empty() {
                body_lines.push(t);
            }
        }
        let tb_start = body_lines.len().saturating_sub(2);
        failures.push(UnittestFailure {
            kind: kind.to_owned(),
            test,
            traceback: body_lines[tb_start..].join(" | "),
        });
    }

    match verdict {
        Verdict::Passed => {
            failures_unreadable = !failures.is_empty();
            if !failures.is_empty() {
                verdict = Verdict::Unknown("the summary says OK but failure blocks were present".into());
                detail = "the summary says OK but failure blocks were present".into();
            }
        }
        Verdict::Failed => {
            let f_cnt = parse_count_after(&detail, "failures=");
            let e_cnt = parse_count_after(&detail, "errors=");
            let expected = f_cnt.unwrap_or(0) + e_cnt.unwrap_or(0);
            failures_unreadable = (f_cnt.is_none() && e_cnt.is_none()) || expected as usize != failures.len();
        }
        Verdict::Unknown(_) => {}
    }

    UnittestResult { verdict, ran, elapsed, skipped, detail, failures, failures_unreadable }
}

/// gen3 `fabd/gatereceipt.py:307` `tail_end`: keep the largest end of `last` (at most `cap` bytes from a stream of
/// `total_bytes`) that fits `max_kept_bytes` (when given), halving until it fits or dropping below `TAIL_FLOOR`.
pub fn tail_end(
    last: &[u8],
    total_bytes: u64,
    cap: usize,
    max_kept_bytes: Option<usize>,
    source: Option<&str>,
) -> Option<(String, TailMeta)> {
    let trimmed_empty = last.iter().all(u8::is_ascii_whitespace);
    if trimmed_empty && total_bytes <= last.len() as u64 {
        return None;
    }
    let mut keep = (total_bytes as usize).min(cap).min(last.len());
    while keep > 0 {
        let slice = &last[last.len() - keep..];
        let kept: String = match std::str::from_utf8(slice) {
            Ok(s) => s.to_owned(),
            Err(_) => slice.utf8_chunks().map(|c| c.valid()).collect(),
        };
        if !kept.is_empty() {
            let truncated = (keep as u64) < total_bytes;
            if truncated && keep < TAIL_FLOOR {
                return None;
            }
            if max_kept_bytes.is_none_or(|limit| kept.len() <= limit) {
                return Some((
                    kept,
                    TailMeta { total_bytes, truncated, source: source.map(str::to_owned) },
                ));
            }
        }
        keep /= 2;
    }
    None
}

/// gen3 `fabd/gatereceipt.py:300` `tail`: tail of a full output string.
pub fn tail(out: &str, cap: usize, max_kept_bytes: Option<usize>, source: Option<&str>) -> Option<(String, TailMeta)> {
    let raw = out.as_bytes();
    let start = raw.len().saturating_sub(cap);
    tail_end(&raw[start..], raw.len() as u64, cap, max_kept_bytes, source)
}

/// gen3 `fabd/gatereceipt.py:291` `read_end`: seek to the last `cap` bytes of `reader` and read at most `cap` bytes
/// without reading the whole stream, returning `(last_bytes, total_size)`.
pub fn read_end<R: Read + Seek>(reader: &mut R, cap: usize) -> io::Result<(Vec<u8>, u64)> {
    let size = reader.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(cap as u64);
    reader.seek(SeekFrom::Start(start))?;
    let to_read = (size - start) as usize;
    let mut buf = Vec::with_capacity(to_read);
    reader.take(to_read as u64).read_to_end(&mut buf)?;
    Ok((buf, size))
}

/// gen3 `fabd/gatereceipt.py:919` `mint`: read a command's output under `protocol` (`Exit` reads only the end via
/// `read_end` unless `unrun_needs` is set; `Unittest` reads the whole output once to count every failure block).
pub fn mint_output<R: Read + Seek>(
    reader: &mut R,
    protocol: Protocol,
    exit_rc: Option<i32>,
    cap: usize,
    unrun_needs: bool,
) -> io::Result<MintOutput> {
    match protocol {
        Protocol::Exit => {
            if unrun_needs {
                reader.seek(SeekFrom::Start(0))?;
                let mut _whole = Vec::new();
                reader.read_to_end(&mut _whole)?;
            }
            let verdict = verdict_from_exit(exit_rc);
            let (last, size) = read_end(reader, cap)?;
            let (stderr_tail, stderr_tail_meta) =
                match tail_end(&last, size, cap, None, Some(DECLARED_OUTPUT_SOURCE)) {
                    Some((k, m)) => (Some(k), Some(m)),
                    None => (None, None),
                };
            Ok(MintOutput {
                verdict,
                ran: None,
                skipped: None,
                detail: String::new(),
                failures: Vec::new(),
                failures_unreadable: false,
                stderr_tail,
                stderr_tail_meta,
            })
        }
        Protocol::Unittest => {
            reader.seek(SeekFrom::Start(0))?;
            let mut whole = Vec::new();
            reader.read_to_end(&mut whole)?;
            let text = String::from_utf8_lossy(&whole);
            let parsed = parse_unittest_output(&text);
            let (stderr_tail, stderr_tail_meta) = if parsed.verdict.is_passed() {
                (None, None)
            } else {
                let (last, size) = read_end(reader, cap)?;
                match tail_end(&last, size, cap, None, None) {
                    Some((k, m)) => (Some(k), Some(m)),
                    None => (None, None),
                }
            };
            Ok(MintOutput {
                verdict: parsed.verdict,
                ran: parsed.ran,
                skipped: parsed.skipped,
                detail: parsed.detail,
                failures: parsed.failures,
                failures_unreadable: parsed.failures_unreadable,
                stderr_tail,
                stderr_tail_meta,
            })
        }
    }
}

#[cfg(test)]
mod event_cap_tests {
    use super::*;

    #[test]
    fn union_receipt_row_with_facts_enforces_event_cap() {
        let want = Want {
            tree: "a".repeat(40),
            tip: "b".repeat(40),
            suite_command: SuiteCommand {
                source: "declared".into(),
                argv: vec!["python3".into(), "-m".into(), "unittest".into()],
                protocol: "exit".into(),
                project: Some("demo".into()),
            },
        };
        let facts = UnionFacts {
            ts: serde_json::json!({"s": 1_764_000_000.0, "n": 0}),
            interpreter: serde_json::json!({"name": "cpython", "version": "3.14.0", "language": "3.14.0", "executable": "/usr/bin/python3.14"}),
            host: serde_json::json!({"node": "n1", "system": "Linux", "release": "6.0", "id": "0123456789abcdef"}),
            label: None,
            wall: Some(1.5),
        };
        let union = Union {
            of: 1,
            nonce: "c".repeat(32),
            inventory_count: 1,
            inventory_sha256: "d".repeat(64),
            entries: vec![UnionEntry {
                index: 1,
                attempt: "e".repeat(16),
                job: format!("job_{}", "1".repeat(24)),
                node: Some("n1".into()),
                receipt: "f".repeat(64),
                covered: 1,
            }],
            ran: Some(1),
            skipped: Some(0),
            failures_unreadable: false,
            unrun: None,
        };
        assert!(union_receipt_row(&want, &"c".repeat(32), &union, &facts).is_ok());
        let mut big = union;
        big.entries[0].receipt = "r".repeat(MAX_EVENT_BYTES);
        assert_eq!(
            union_receipt_row(&want, &"c".repeat(32), &big, &facts),
            Err(UnionRefusal::OverEventCap)
        );
    }
}
