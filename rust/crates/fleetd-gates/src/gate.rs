//! The declared gate's decisions, as a pure module: what a project declares, whether a plan may run,
//! and whether an imported receipt is this call's. It submits no job, reads no file, and runs no git: the fab seam submits, the receipt codec
//! decodes and hashes, the fs layer reads. This module decides.
//!
//! Deliberately NOT covered, named so no reader assumes it is here:

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};

use fleetd_infra::json::encode;

// ------------------------------------------------------------------------------------------------ verdicts

/// A gate's outcome, three ways.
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

pub fn verdict_from_exit(rc: Option<i32>) -> Verdict {
    match rc {
        Some(0) => Verdict::Passed,
        Some(_) => Verdict::Failed,
        None => Verdict::Unknown("the declared command never exited; there is no exit status to read".into()),
    }
}

// ------------------------------------------------------------------------------------------------ declaration

/// A loosely-typed value from a declaration file, so a shape error is a refusal and never a panic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclValue {
    Str(String),
    Int(i64),
    Array(Vec<DeclValue>),
    Bool(bool),
    Null,
}

pub type DeclMap = BTreeMap<String, DeclValue>;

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
    Count(u32),
    Auto,
    Needs,
}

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

/// Why a declared block cannot become a `Plan`.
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

pub fn validate(project: Option<&str>, declared: &DeclMap, source: PlanSource) -> Result<Plan, DeclareRefusal> {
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
    let protocol = match declared.get("protocol") {
        None => Protocol::Exit,
        Some(DeclValue::Str(s)) if s == "exit" => Protocol::Exit,
        Some(DeclValue::Str(s)) if s == "unittest" => Protocol::Unittest,
        Some(_) => return Err(DeclareRefusal::Protocol),
    };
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
            DeclValue::Int(n) if *n >= 2 => ShardsDecl::Count(u32::try_from(*n).map_err(|_| DeclareRefusal::Shards)?),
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeState {
    pub head: Option<String>,
    pub tree: Option<String>,
    pub dirty: bool,
}

impl TreeState {
    pub fn is_clean_candidate(&self) -> bool {
        self.head.is_some() && !self.dirty
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PinRefusal {
    /// The ref did not resolve to a full 40-hex commit in the caller's checkout.
    BaselineUnreadable,
    /// The candidate is dirty or unreadable, so the baseline cannot be appended to a receipt that binds it.
    CandidateNotClean,
}

pub fn is_full_commit_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Resolve the declared baseline into the argv.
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

// ------------------------------------------------------------------------------------------------ job identity

/// Whether `bound`, the job a shard names, is `job`.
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuiteCommand {
    pub source: String,
    pub argv: Vec<String>,
    pub protocol: String,
    pub project: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiptBinding {
    pub tree: String,
    pub head: String,
    pub suite_command: SuiteCommand,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    pub tree: String,
    pub tip: String,
    pub suite_command: SuiteCommand,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeProfile {
    pub profile: String,
    pub job: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportRefusal {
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

pub fn import_check(
    row: &ReceiptBinding,
    want: Option<&Want>,
    profile: &HomeProfile,
    job: Option<&str>,
) -> Result<(), ImportRefusal> {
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
    match (job, &profile.job) {
        (None, _) => Ok(()),
        (Some(_), None) => Err(ImportRefusal::ProfileNoJob),
        (Some(expected), Some(named)) if names_job(named, expected) => Ok(()),
        (Some(_), Some(_)) => Err(ImportRefusal::ProfileOtherJob),
    }
}

// ------------------------------------------------------------------------------------------------ unrun block and event cap

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unrun {
    pub needs: Vec<String>,
    pub modules: i64,
    pub tests: i64,
    pub held: Vec<String>,
}

pub fn unrun_text(block: &Unrun) -> String {
    format!(
        "UNRUN {} module(s), {} test(s) held back, not run: this gate's caller holds no grant for {}",
        block.modules,
        block.tests,
        block.needs.join(",")
    )
}

pub const MAX_EVENT_BYTES: usize = 64 * 1024;

pub fn encode_event(row: &serde_json::Value) -> Result<Vec<u8>, fleetd_infra::json::Error> {
    let mut bytes = encode(row)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn fits_event(row: &serde_json::Value) -> Result<bool, fleetd_infra::json::Error> {
    Ok(encode_event(row)?.len() <= MAX_EVENT_BYTES)
}

// ------------------------------------------------------------------------------------------------ output tail & mint

pub const DECLARED_OUTPUT_SOURCE: &str = "declared-command-output";
pub const TAIL_FLOOR: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailMeta {
    pub total_bytes: u64,
    pub truncated: bool,
    pub source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnittestFailure {
    pub kind: String,
    pub test: String,
    pub traceback: String,
}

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

pub fn tail(out: &str, cap: usize, max_kept_bytes: Option<usize>, source: Option<&str>) -> Option<(String, TailMeta)> {
    let raw = out.as_bytes();
    let start = raw.len().saturating_sub(cap);
    tail_end(&raw[start..], raw.len() as u64, cap, max_kept_bytes, source)
}

pub fn read_end<R: Read + Seek>(reader: &mut R, cap: usize) -> io::Result<(Vec<u8>, u64)> {
    let size = reader.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(cap as u64);
    reader.seek(SeekFrom::Start(start))?;
    let to_read = (size - start) as usize;
    let mut buf = Vec::with_capacity(to_read);
    reader.take(to_read as u64).read_to_end(&mut buf)?;
    Ok((buf, size))
}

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

