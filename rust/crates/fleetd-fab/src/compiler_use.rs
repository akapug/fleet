//! Compiler-use classification, per-custody scratch end-use book, whole-ask disk claim
//! accounting, dry-run-only GC claim preview, and per-project warm target slot bounds.

use serde::{Deserialize, Serialize};
use crate::programs::Programs;
use serde_json::Value;
use crate::job_tmp::{Learned, TmpUse};
use std::collections::{BTreeMap, BTreeSet};

pub const GIB: u64 = 1 << 30;
pub const MIB: u64 = 1 << 20;
const SHELL_READ_MAX_DEPTH: usize = 2;
const FAMILY_QUANTILE: f64 = 0.9;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompilerUse { None, Rust }

impl CompilerUse {
    pub fn parse(raw: &str) -> Result<Self, String> { match raw { "none" => Ok(Self::None), "rust" => Ok(Self::Rust), _ => Err("compiler_use is none or rust".into()) } }
    pub fn as_str(self) -> &'static str { match self { Self::None => "none", Self::Rust => "rust" } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellCompilerUse { #[default] None, Read }

impl ShellCompilerUse {
    pub fn parse(raw: &str) -> Result<Self, String> { match raw { "none" => Ok(Self::None), "read" => Ok(Self::Read), _ => Err("ci.shell_compiler_use must be one of none, read".into()) } }
}

/// `ci.compiler_use_default`: what a job that declares no compiler use runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompilerUseDefault { #[default] Auto, None }

impl CompilerUseDefault {
    pub fn parse(raw: &str) -> Result<Self, String> { match raw { "auto" => Ok(Self::Auto), "none" => Ok(Self::None), _ => Err("ci.compiler_use_default must be one of auto, none".into()) } }
}

/// The manifests, in the order read, whose `[workspace]` table makes a source tree a Cargo workspace.
pub const WORKSPACE_MANIFESTS: [&str; 2] = ["Cargo.toml", "rust/Cargo.toml"];

/// A Cargo manifest declares a workspace when a line opens the `[workspace]` table or one of its subtables.
pub fn manifest_declares_workspace(text: &str) -> bool {
    text.lines().map(|l| l.split_once('#').map_or(l, |(head, _)| head).trim()).any(|l| l == "[workspace]" || l.starts_with("[workspace."))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoExtension { pub compiler: Vec<String>, pub noncompiler: Vec<String> }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilerUseCatalog {
    pub direct_programs: BTreeMap<String, Vec<String>>, pub cargo_extensions: BTreeMap<String, CargoExtension>,
    pub cargo_noncompiler_commands: Vec<String>, pub cargo_leading_flags: Vec<String>,
    pub value_options: BTreeMap<String, Vec<String>>, pub wrapped_programs: Vec<String>,
    pub shell_programs: Vec<String>, pub env_programs: Vec<String>, pub query_arguments: Vec<String>,
}

fn words(s: &str) -> Vec<String> { s.split_whitespace().map(str::to_string).collect() }

impl Default for CompilerUseCatalog {
    fn default() -> Self {
        Self {
            direct_programs: BTreeMap::from([
                ("cargo".into(), words("build test check run bench rustc clippy nextest doc rustdoc fix install package publish")),
                ("rustc".into(), Vec::new()),
            ]),
            cargo_extensions: BTreeMap::from([("nextest".into(), CargoExtension {
                compiler: words("run list archive"), noncompiler: words("show-config self help"),
            })]),
            cargo_noncompiler_commands: words("help version metadata fetch search login logout owner update clean generate-lockfile tree locate-project pkgid read-manifest info add remove fmt"),
            cargo_leading_flags: words("-v -vv --verbose -q --quiet --locked --offline --frozen --list"),
            value_options: BTreeMap::from([
                ("cargo".into(), words("--color --config --manifest-path --lockfile-path --target-dir --build-dir --jobs -j --package -p --exclude --features -F --target --profile --message-format --registry --index --root --path --git --branch --tag --rev --bin --example --test --bench -Z")),
                ("rustc".into(), words("--crate-name --crate-type --edition --emit --print --target --out-dir --extern --cfg --check-cfg --error-format --json --color --cap-lints --sysroot --remap-path-prefix -o -L -l -C -Z -A -W -D -F")),
            ]),
            wrapped_programs: words("just make gmake"), shell_programs: words("bash sh dash"),
            env_programs: words("env"), query_arguments: words("--help -h --version -V"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification { pub compiler_use: CompilerUse, pub notes: Vec<String> }

impl Classification {
    pub fn compiler_note(&self) -> Option<String> { (!self.notes.is_empty()).then(|| self.notes.join("; ")) }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassifyError { Conflict(String) }

fn basename(w: &str) -> &str { w.rsplit('/').next().unwrap_or(w) }
fn has(list: &[String], target: &str) -> bool { list.iter().any(|x| x == target) }
fn opts_for<'a>(cfg: &'a CompilerUseCatalog, program: &str) -> &'a [String] { cfg.value_options.get(program).map_or(&[], Vec::as_slice) }
fn is_shell_prefix(w: &str, with_export: bool) -> bool {
    matches!(w, "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "{" | "time" | "exec") || (with_export && w == "export")
}
fn jstr<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }

fn unknown_use(why: &str, notes: &mut Vec<String>) -> CompilerUse {
    notes.push(format!("compiler-use: {why}; this job gets no warm target and runs as none"));
    CompilerUse::None
}

fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(n, _)| {
        let mut b = n.bytes();
        b.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
    })
}

fn classify_direct(program: &str, args: &[&str], cfg: &CompilerUseCatalog, notes: &mut Vec<String>) -> CompilerUse {
    let (values, cargo_direct) = (opts_for(cfg, program), cfg.direct_programs.get("cargo").map_or(&[][..], Vec::as_slice));
    let (mut pos, mut i) = (Vec::new(), 0usize);
    while i < args.len() {
        let arg = args[i];
        if arg == "--" { break; }
        if program == "cargo" && i == 0 && arg.starts_with('+') && arg.len() > 1 { i += 1; continue; }
        if has(values, arg) { if i + 1 == args.len() { return unknown_use("option operand missing", notes); } i += 2; continue; }
        let attached = values.iter().any(|v| if v.starts_with("--") { arg.strip_prefix(v.as_str()).is_some_and(|r| r.starts_with('=')) } else { arg.starts_with(v.as_str()) && arg.len() > v.len() });
        if attached { i += 1; continue; }
        if has(&cfg.query_arguments, arg) {
            if program == "cargo" && !pos.is_empty() && !has(cargo_direct, pos[0]) && !has(&cfg.cargo_noncompiler_commands, pos[0]) {
                return unknown_use("Cargo query or alias unknown", notes);
            }
            return CompilerUse::None;
        }
        if pos.is_empty() && program == "cargo" && arg.starts_with('-') {
            if !has(&cfg.cargo_leading_flags, arg) { return unknown_use("leading Cargo option unknown", notes); }
        } else if !arg.starts_with('-') { pos.push(arg); }
        i += 1;
    }
    if args.is_empty() { return CompilerUse::None; }
    if program != "cargo" { return CompilerUse::Rust; }
    let Some(&cmd) = pos.first() else { return CompilerUse::None };
    if let Some(ext) = cfg.cargo_extensions.get(cmd) {
        return match pos.get(1) {
            Some(&sub) if has(&ext.compiler, sub) => CompilerUse::Rust,
            Some(&sub) if has(&ext.noncompiler, sub) => CompilerUse::None,
            _ => unknown_use("Cargo extension command unknown", notes),
        };
    }
    if has(cargo_direct, cmd) { CompilerUse::Rust } else if has(&cfg.cargo_noncompiler_commands, cmd) { CompilerUse::None }
    else { unknown_use("Cargo command or alias unknown", notes) }
}

fn strip_env_prefix<'a>(mut argv: &'a [&'a str], cfg: &CompilerUseCatalog) -> Option<&'a [&'a str]> {
    if argv.first().is_some_and(|w| has(&cfg.env_programs, basename(w))) {
        argv = &argv[1..];
        while argv.first().is_some_and(|w| is_assignment(w)) { argv = &argv[1..]; }
        if argv.first().is_some_and(|w| w.starts_with('-')) { return None; }
    }
    Some(argv)
}

/// A shell's `-c SCRIPT` and the words after it: `$0` then the script's positional parameters.
fn shell_script<'a>(argv: &'a [&'a str], cfg: &CompilerUseCatalog) -> Option<(&'a str, &'a [&'a str])> {
    if !argv.first().is_some_and(|w| has(&cfg.shell_programs, basename(w))) { return None; }
    for (idx, &w) in argv.iter().enumerate().skip(1) {
        let cluster = w.strip_prefix('-').is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphabetic()));
        if !cluster || w.contains('o') || w.contains('O') { return None; }
        if w.contains('c') { return argv.get(idx + 1).map(|&s| (s, &argv[idx + 2..])); }
    }
    None
}

pub(crate) fn tokenize_shell(script: &str) -> Option<Vec<(String, bool)>> {
    let (mut tokens, mut cur, mut in_word, mut chars) = (Vec::new(), String::new(), false, script.chars().peekable());
    let flush = |t: &mut Vec<(String, bool)>, c: &mut String, w: &mut bool| { if *w { t.push((std::mem::take(c), false)); *w = false; } };
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\r' => flush(&mut tokens, &mut cur, &mut in_word),
            '\n' | '(' | ')' => { flush(&mut tokens, &mut cur, &mut in_word); tokens.push((ch.to_string(), true)); }
            '#' if !in_word => { while chars.peek().is_some_and(|&c| c != '\n') { chars.next(); } }
            ';' | '<' | '>' | '|' | '&' => {
                flush(&mut tokens, &mut cur, &mut in_word);
                let mut op = ch.to_string();
                while let Some(&n) = chars.peek().filter(|&&n| matches!(n, ';' | '<' | '>' | '|' | '&')) { op.push(n); chars.next(); }
                tokens.push((op, true));
            }
            '\'' => {
                in_word = true;
                if !chars.by_ref().any(|q| if q == '\'' { true } else { cur.push(q); false }) { return None; }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(q) = chars.next() {
                    if q == '"' { closed = true; break; }
                    if q == '\\' {
                        let esc = chars.next()?;
                        if matches!(esc, '"' | '\\' | '$' | '`') { cur.push(esc); }
                        else if esc != '\n' { cur.push('\\'); cur.push(esc); }
                    } else { cur.push(q); }
                }
                if !closed { return None; }
            }
            '\\' => { let esc = chars.next()?; if esc != '\n' { in_word = true; cur.push(esc); } }
            _ => { in_word = true; cur.push(ch); }
        }
    }
    flush(&mut tokens, &mut cur, &mut in_word);
    Some(tokens)
}

pub(crate) fn split_shell_commands(script: &str) -> Option<Vec<Vec<String>>> {
    let (mut commands, mut cmd, mut skip) = (Vec::new(), Vec::new(), false);
    for (tok, operator) in tokenize_shell(script)? {
        if skip { skip = false; }
        else if operator && matches!(tok.as_str(), ";" | ";;" | "&" | "&&" | "|" | "||" | "|&" | "(" | ")" | "\n") { commands.push(std::mem::take(&mut cmd)); }
        else if operator && tok.bytes().all(|b| matches!(b, b'<' | b'>' | b'&')) && (tok.contains('<') || tok.contains('>')) { skip = true; }
        else { cmd.push(tok); }
    }
    commands.push(cmd);
    Some(commands)
}

pub(crate) fn literal_inline_script<'a>(argv: &'a [&'a str], cfg: &CompilerUseCatalog) -> Option<&'a str> {
    shell_script(strip_env_prefix(argv, cfg)?, cfg).map(|(script, _)| script)
}

fn script_invocation<'a>(argv: &'a [&'a str], cfg: &CompilerUseCatalog) -> Option<(&'a str, &'a [&'a str])> {
    let (prog, args) = strip_env_prefix(argv, cfg)?.split_first()?;
    if !has(&cfg.shell_programs, basename(prog)) { return (prog.contains('/') && prog.ends_with(".sh")).then_some((*prog, args)); }
    let mut i = 0;
    while let Some(&w) = args.get(i) {
        if w == "--" { return args.get(i + 1).map(|&p| (p, &args[i + 2..])); }
        if matches!(w, "-o" | "+o" | "-O" | "+O") { i += 2; continue; }
        if w.starts_with('-') && !w.starts_with("--") && w[1..].contains('c') { return None; }
        if (w.starts_with('-') || w.starts_with('+')) && w.len() > 1 { i += 1; continue; }
        return Some((w, &args[i + 1..]));
    }
    None
}

pub(crate) fn literal_script_path<'a>(argv: &'a [&'a str], cfg: &CompilerUseCatalog) -> Option<&'a str> { script_invocation(argv, cfg).map(|(p, _)| p) }

fn looks_like_rust_target(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if s.is_empty() || s.len() > 128 || s.contains("..") || s.ends_with(".json") || parts.iter().any(|p| p.is_empty())
        || !s.as_bytes()[0].is_ascii_alphanumeric() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b)) { return false; }
    if parts.len() == 2 { return parts[0].starts_with("wasm") && matches!(parts[1], "wasi" | "wasip1" | "wasip2" | "none"); }
    const ARCHS: &str = "x86_64 x86_64h i386 i586 i686 arm arm64ec s390x nvptx64 hexagon m68k xtensa csky bpfel bpfeb avr msp430";
    const PFX: &[&str] = &["aarch64", "armeb", "armv", "thumbv", "riscv32", "riscv64", "powerpc", "mips", "sparc", "loongarch", "wasm32", "wasm64"];
    const TAGS: &str = "unknown linux apple darwin ios tvos watchos visionos windows pc freebsd netbsd openbsd dragonfly solaris illumos fuchsia redox haiku vxworks nto aix hurd uefi none android androideabi msvc elf emscripten cuda ohos sgx fortanix uwp espidf vita horizon teeos hermit trusty nuttx rtems cygwin mingw";
    (3..=4).contains(&parts.len()) && (ARCHS.split(' ').any(|a| a == parts[0]) || PFX.iter().any(|p| parts[0].starts_with(p))) && parts[1..].iter().any(|&p| TAGS.split(' ').any(|t| t == p) || ["gnu", "musl", "eabi", "wasi"].iter().any(|q| p.starts_with(q)))
}

fn visit_target_flags(args: &[&str], opts: &[String], triple_only: bool, visit: &mut impl FnMut(&str)) {
    let mut iter = args.iter().copied();
    while let Some(word) = iter.next() {
        if word == "--" { break; }
        if let Some(t) = if word == "--target" { iter.next() } else { word.strip_prefix("--target=") } { if !triple_only || looks_like_rust_target(t) { visit(t); } }
        else if has(opts, word) { iter.next(); }
    }
}

pub(crate) fn visit_rust_targets(argv: &[&str], cfg: &CompilerUseCatalog, build_kind: bool, mut visit: impl FnMut(&str)) {
    let mut rest = if argv.first().is_some_and(|w| basename(w) == "env") { &argv[1..] } else { argv };
    while let Some((&w, tail)) = rest.split_first().filter(|(w, _)| is_assignment(w)) {
        if let Some(t) = w.strip_prefix("CARGO_BUILD_TARGET=") { visit(t); }
        rest = tail;
    }
    let Some((&cmd, args)) = rest.split_first() else { return; };
    let prog = basename(cmd);
    if matches!(prog, "cargo" | "rustc") {
        let (opts, mut notes) = (opts_for(cfg, prog), Vec::new());
        if classify_direct(prog, args, cfg, &mut notes) == CompilerUse::Rust { visit_target_flags(args, opts, false, &mut visit); }
        else if prog == "cargo" && !notes.is_empty() && !args.iter().take_while(|&&w| w != "--").any(|w| has(&cfg.query_arguments, w)) { visit_target_flags(args, opts, true, &mut visit); }
    } else if let Some((_, s_args)) = script_invocation(rest, cfg) { visit_target_flags(s_args, &[], true, &mut visit); }
    else if let Some((_, after)) = strip_env_prefix(rest, cfg).and_then(|r| shell_script(r, cfg)) { visit_target_flags(after.get(1..).unwrap_or_default(), &[], true, &mut visit); }
    else if prog == "cross" || has(&cfg.wrapped_programs, prog) || (build_kind && !has(&cfg.shell_programs, prog)) { visit_target_flags(args, &[], true, &mut visit); }
}

pub(crate) fn visit_script_rust_targets(script: &str, cfg: &CompilerUseCatalog, mut visit: impl FnMut(&str)) {
    let Some(cmds) = script_commands(script) else { return; };
    for cmd in cmds {
        let argv: Vec<_> = cmd.iter().map(String::as_str).skip_while(|w| is_shell_prefix(w, true)).collect();
        visit_rust_targets(&argv, cfg, false, &mut visit);
    }
}

/// A literal shell script's commands as words, or None when it does not read as words. The compiler classifier's words
/// are not a shell interpreter: a script with constructs that make data look like commands to a lexer (heredocs and
/// substitutions) is not read, rather than guessed.
pub(crate) fn script_commands(script: &str) -> Option<Vec<Vec<String>>> {
    if script.contains(['`', '\0']) || ["<<", "$(", "<(", ">("].iter().any(|p| script.contains(p)) { return None; }
    split_shell_commands(script)
}

/// One command's words from its program on: the shell keywords and VAR=value assignments before it dropped.
pub(crate) fn command_words(cmd: &[String]) -> Vec<&str> {
    cmd.iter().map(String::as_str).skip_while(|w| is_shell_prefix(w, true) || is_assignment(w)).collect()
}

fn read_shell(argv: &[&str], cfg: &CompilerUseCatalog, notes: &mut Vec<String>, depth: usize) -> CompilerUse {
    let Some(script) = literal_inline_script(argv, cfg) else { return CompilerUse::None };
    let Some(commands) = split_shell_commands(script) else { return unknown_use("the shell script does not read as words", notes) };
    for owned in commands {
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let mut s = refs.as_slice();
        while s.first().is_some_and(|&w| is_shell_prefix(w, false) || is_assignment(w)) { s = &s[1..]; }
        let Some(parts) = strip_env_prefix(s, cfg) else { continue };
        let Some(&cmd) = parts.first() else { continue };
        let prog = basename(cmd);
        if cfg.direct_programs.contains_key(prog) && classify_direct(prog, &parts[1..], cfg, notes) == CompilerUse::Rust {
            notes.push(format!("compiler-use: rust, read from the shell script's `{}` (ci.shell_compiler_use read)", parts[..parts.len().min(2)].join(" ")));
            return CompilerUse::Rust;
        }
        if has(&cfg.shell_programs, prog) && depth + 1 < SHELL_READ_MAX_DEPTH && read_shell(parts, cfg, notes, depth + 1) == CompilerUse::Rust {
            return CompilerUse::Rust;
        }
    }
    CompilerUse::None
}

fn workspace_rust(manifest: &str) -> Classification {
    let note = format!("compiler-use: rust, no --compiler-use given and the tree has a Cargo workspace ({manifest}; ci.compiler_use_default auto, --compiler-use none opts out)");
    Classification { compiler_use: CompilerUse::Rust, notes: vec![note] }
}

/// `workspace` is the Cargo workspace manifest of the job's source tree when `ci.compiler_use_default` is auto
/// (`WORKSPACE_MANIFESTS`); it decides only what argv inference cannot: a wrapper, a script or another program.
pub fn classify(declared: Option<CompilerUse>, argv: &[&str], cfg: &CompilerUseCatalog, shell: ShellCompilerUse, workspace: Option<&str>) -> Result<Classification, ClassifyError> {
    let mut notes = Vec::new();
    let Some(&first) = argv.first() else { return Ok(Classification { compiler_use: declared.unwrap_or(CompilerUse::None), notes }) };
    let prog = basename(first);
    let undeclared_workspace = workspace.filter(|_| declared.is_none());
    if has(&cfg.wrapped_programs, prog) {
        if declared == Some(CompilerUse::Rust) { return Ok(Classification { compiler_use: CompilerUse::Rust, notes }); }
        if let Some(manifest) = undeclared_workspace { return Ok(workspace_rust(manifest)); }
        let compiler_use = unknown_use(&format!("{prog} wraps whatever it runs and no --compiler-use rust says this one compiles"), &mut notes);
        return Ok(Classification { compiler_use, notes });
    }
    if declared == Some(CompilerUse::Rust) { return Ok(Classification { compiler_use: CompilerUse::Rust, notes }); }
    if cfg.direct_programs.contains_key(prog) {
        let inferred = classify_direct(prog, &argv[1..], cfg, &mut notes);
        if declared == Some(CompilerUse::None) && inferred == CompilerUse::Rust {
            return Err(ClassifyError::Conflict("this argv compiles Rust and --compiler-use says none".into()));
        }
        return Ok(Classification { compiler_use: declared.unwrap_or(inferred), notes });
    }
    let compiler_use = if declared.is_none() && shell == ShellCompilerUse::Read { read_shell(argv, cfg, &mut notes, 0) } else { CompilerUse::None };
    match undeclared_workspace {
        Some(_) if compiler_use == CompilerUse::None && Programs::compile_no_rust(argv) => {
            notes.push("compiler-use: none, every program this command runs is known to compile no Rust, so it leases no warm target (--compiler-use rust asks for one)".to_owned());
            Ok(Classification { compiler_use, notes })
        }
        Some(manifest) if compiler_use == CompilerUse::None => Ok(workspace_rust(manifest)),
        _ => Ok(Classification { compiler_use, notes }),
    }
}

// Per-custody scratch end-use book & cold-evidence provenance
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ScratchTarget { #[serde(rename = "leased-slot")] LeasedSlot, #[serde(rename = "cold-room")] ColdRoom }

impl ScratchTarget {
    pub fn parse(raw: &str) -> Option<Self> { match raw { "leased-slot" => Some(Self::LeasedSlot), "cold-room" => Some(Self::ColdRoom), _ => None } }
    pub fn as_str(self) -> &'static str { match self { Self::LeasedSlot => "leased-slot", Self::ColdRoom => "cold-room" } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric { MemoryBytes, ScratchBytes }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub job_id: String, pub memory_bytes: Option<u64>,
    /// `memory_bytes` is a sampled reading (a node run's sampler, `.resources` memory, or a lookup's live `memused-v1`),
    /// which a spike between two reads never shows: a lower bound on the run's memory, never its peak
    /// (`ScratchBook::admission_memory`). False: the whole peak was reported.
    pub memory_sampled: bool,
    pub scratch_bytes: Option<u64>,
    /// `scratch_bytes` is the most the run was read to hold while it ran, not only what it left at its end.
    pub scratch_peak: bool,
    /// `Some(None)` is a recorded none request, never a classifier's default.
    pub compiler_use: Option<CompilerUse>, pub scratch_target: Option<ScratchTarget>,
    pub unmetered: bool,
    /// Its job failed, or was killed: its memory teaches its own kind alone, never its family's prior.
    pub failed: bool,
    /// A leased-slot run's room and slot, apart (the lookup's `slot-v2`): what `scratch_need_on` charges a node.
    pub slot_use: Option<SlotUse>,
    /// Its RAM tmp's use (the lookup's `tmp-v1`); None for a run whose tmp was on disk.
    pub tmp: Option<TmpUse>,
    pub host: String,
    /// Its job was land work or a landing's own test (JobEngine::sizes_land_disk), not merely one at a reserve priority: a run `land_need` reads.
    pub land: bool,
    /// Whether cargo used the build folder it was given (the lookup's `cargo-v1`). None: unread, or a failed run that did not
    /// reach it, which says nothing of the next.
    pub cargo: Option<bool>,
}

/// One leased-slot run on `host` in its repo's slot `index`, ended at `at_ms`: the most its room was read to hold (at its end, the scratch reading less the slot at
/// exit, or while it ran), and its slot as leased and at exit; `kept` when the exit trim left the slot whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotUse { pub host: String, pub index: u64, pub room_bytes: Option<u64>, pub lease_bytes: Option<u64>, pub exit_bytes: Option<u64>, pub kept: bool, pub at_ms: u64 }

impl Sample {
    fn used(&self, m: Metric) -> Option<u64> { match m { Metric::MemoryBytes => self.memory_bytes, Metric::ScratchBytes => self.scratch_bytes } }

    /// What a metered run that built from nothing held at its end: its own room, or its room and a slot it leased empty. A
    /// run over a warm slot says nothing of that, nor does a reading with no custody mode.
    fn wrote_from_nothing(&self) -> Option<u64> {
        let empty = match self.scratch_target? {
            ScratchTarget::ColdRoom => true,
            ScratchTarget::LeasedSlot => self.slot_use.as_ref()?.lease_bytes? < EMPTY_SLOT_BYTES,
        };
        self.scratch_bytes.filter(|&b| empty && !self.unmetered && b > 0)
    }

    fn own_scratch_witness(&self) -> bool {
        self.scratch_target.is_some() || (self.compiler_use == Some(CompilerUse::None) && !self.unmetered)
    }
}

/// A node's scratch need under the cold figure, over the warm slot the next lease there takes (`ScratchBook::scratch_need_on`):
/// the bytes it needs past that slot, the slot's index, and what it held as its latest run released it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmNeed { pub need: u64, pub slot: u64, pub held: u64 }

/// In `WarmNeed::slot`: one of the repo's warm slots on the node, none of them sure (engine slot_pick likely_warm).
pub const ANY_SLOT: u64 = u64::MAX;

impl WarmNeed { pub fn sure(&self) -> bool { self.slot != ANY_SLOT } }

/// A repo's unleased warm slots on one node as its probe read them beside the free space (`probe::SlotNow::idle`): each
/// slot's bytes by index as its last exit left them, and when that probe read them (`ScratchBook::scratch_need_on`).
/// `leased`: the slot the same reading names for each attempt that leases one (`probe::SlotNow::held`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdleSlots { pub at_ms: u64, pub bytes: BTreeMap<u64, u64>, pub leased: BTreeMap<String, u64> }

/// A kind's warm-slot figures on one node (`ScratchBook::slot_terms`): its room's end occupancy (the largest of its
/// leased runs anywhere), its slot growth there (the most one run grew its slot over the bytes as leased) and its own
/// slot there at its largest exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotTerms { pub room: u64, pub growth: u64, pub full: u64 }

impl SlotTerms {
    /// What a run still needs from the free disk beside a warm slot that held `lease` bytes as it took it and holds
    /// `held` now (the planner's prediction passes the same figure twice): its room, plus the larger of its growth with
    /// the refill of whatever it removed of what it leased (`lease - held`), and what the slot lacks of the kind's own
    /// at its exits (another kind's run in it, a trim: neon read-after addendum #4); never more than `cold` (room plus a
    /// whole slot), never under `ask`.
    pub fn need(&self, ask: u64, cold: u64, lease: u64, held: u64) -> u64 {
        self.room.saturating_add(self.slot_bytes(lease, held)).max(ask).min(cold)
    }

    /// The slot's own part of `need`.
    pub fn slot_bytes(&self, lease: u64, held: u64) -> u64 {
        let held = held.min(lease);
        self.growth.saturating_add(lease - held).max(self.full.saturating_sub(held))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindKey {
    pub project: String, pub repo: String, pub kind: String, pub family: Option<String>,
    /// For a cargo test: its family with the crates it tests and whether it names tests (reds_first::tests_of).
    pub tests: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookPolicy {
    pub learned_memory: bool, pub learned_scratch: bool,
    pub memory_family_prior: bool, pub scratch_family_prior: bool,
    pub meter_runs: usize, pub learned_claim_runs: usize,
    pub meter_max_rows: usize,
    pub scratch_bash_cold_scoped_prior: bool,
    pub scratch_bash_cold_prior_kinds: usize,
    pub memory_own_sampled_runs: usize,
    /// placement.memory_own_headroom_pct: what a kind measured by its sampled runs is charged over its highest reading,
    /// for the spike a once-a-second sampler can miss between two reads.
    pub memory_own_headroom_pct: u64,
}

impl Default for BookPolicy {
    fn default() -> Self {
        Self { learned_memory: true, learned_scratch: true, memory_family_prior: true, scratch_family_prior: true,
            meter_runs: 3, learned_claim_runs: 3, meter_max_rows: 512, scratch_bash_cold_scoped_prior: true, scratch_bash_cold_prior_kinds: 3,
            memory_own_sampled_runs: DEFAULT_MEMORY_OWN_SAMPLED_RUNS, memory_own_headroom_pct: DEFAULT_MEMORY_OWN_HEADROOM_PCT }
    }
}

pub(crate) const BASH_COLD_SCOPE: &str = "placement.scratch_bash_cold_scoped_prior";
pub(crate) const BASH_COLD_KINDS: &str = "placement.scratch_bash_cold_prior_kinds";

pub(crate) const MEMORY_OWN_RUNS: &str = "placement.memory_own_sampled_runs";
pub(crate) const MEMORY_OWN_HEADROOM: &str = "placement.memory_own_headroom_pct";
/// The prior's name when job.kinds memory_gb sets it (ScratchBook::programs_memory): no program's.
pub const MEMORY_UNSEEN: &str = "unseen program";
pub const DEFAULT_MEMORY_OWN_SAMPLED_RUNS: usize = 3;
pub const DEFAULT_MEMORY_OWN_HEADROOM_PCT: u64 = 25;

/// placement.memory_own_sampled_runs (an integer >= 0) or placement.memory_own_headroom_pct (an integer 0..=1000).
pub(crate) fn parse_memory_own(key: &str, value: &Value) -> Result<u64, String> {
    let max = if key == MEMORY_OWN_HEADROOM { 1000 } else { u64::from(u32::MAX) };
    value.as_u64().filter(|&n| n <= max).ok_or_else(|| format!("policy.{key} must be an integer from 0 to {max}"))
}

pub(crate) fn parse_bash_cold_kinds(value: &Value) -> Result<usize, String> {
    value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n >= 1)
        .ok_or_else(|| format!("policy.{BASH_COLD_KINDS} must be an integer >= 1"))
}

pub(crate) const NET_MARGIN: &str = "placement.scratch_net_margin_pct";

/// How a job no run of its own kind measured is charged (`ScratchBook::net_scratch`): the `percentile` of what
/// builds from nothing wrote in its repo under its own compiler use, its program family's runs there when the book
/// holds `family_runs`, else the repo's when it holds `repo_runs`, raised by `margin_pct` for the runs that end
/// holding less than they grew to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetRule { percentile: u64, margin_pct: u64, family_runs: usize, repo_runs: usize }

impl Default for NetRule {
    fn default() -> Self { Self { percentile: 90, margin_pct: 50, family_runs: 10, repo_runs: 20 } }
}

impl NetRule {
    /// The rule with its margin as `get` reads it (placement.scratch_net_margin_pct: a house short of disk lowers it).
    pub(crate) fn read<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Self {
        let d = Self::default();
        Self { margin_pct: get(NET_MARGIN).and_then(|v| parse_net_margin(v).ok()).unwrap_or(d.margin_pct), ..d }
    }

    pub(crate) fn raised(&self, bytes: u64) -> u64 {
        bytes.saturating_add(u64::try_from(u128::from(bytes) * u128::from(self.margin_pct) / 100).unwrap_or(u64::MAX))
    }
}

pub(crate) fn parse_net_margin(value: &Value) -> Result<u64, String> {
    value.as_u64().filter(|n| *n <= 1000).ok_or_else(|| format!("policy.{NET_MARGIN} must be an integer from 0 to 1000"))
}

/// What `ScratchBook::net_scratch` read a build from nothing by: the kind's own such runs (`proven` once
/// placement.learned_claim_runs of them were read while they ran, `Sample::scratch_peak`), or the runs `of` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NetScratch { Kind { bytes: u64, proven: bool }, Prior { bytes: u64, of: String } }

/// The runs that must agree before a program is taken for one that starts no cargo: one alone may have had nothing to build.
const NO_CARGO_RUNS: usize = 2;

/// A slot leased with less than this was as good as empty: the run built it from nothing.
const EMPTY_SLOT_BYTES: u64 = 256 * MIB;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchEstimate { pub bytes: Option<u64>, pub family: Option<String> }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchAdmission { pub need: Option<u64>, pub family: Option<String> }

/// One kind's runs on one node; `seen` orders the rows by when each last learned a run (meter_max_rows).
#[derive(Debug, Clone)]
struct BookRow { family: Option<String>, samples: Vec<Sample>, seen: u64 }

type RowKey = (String, String, String, String);

/// `slots`: each warm slot's latest exit by (project, repo, node, index), whichever kind ran in it. A row keeps a kind's
/// last few runs, so the runs of one kind in one slot pushed out its reading of another. `tmp_full`: the last run of each
/// (project, repo, kind) that filled its RAM tmp, kept past the row's few runs, which its next runs on disk would push out.
#[derive(Debug, Clone)]
pub struct ScratchBook { pub policy: BookPolicy, rows: BTreeMap<RowKey, BookRow>, slots: BTreeMap<(String, String, String, u64), SlotUse>, tmp_full: BTreeMap<(String, String, String), TmpUse>, learned: u64 }

fn quantile_u64(values: &[u64], q: f64) -> Option<u64> {
    if values.is_empty() { return None; }
    let mut s = values.to_vec();
    s.sort_unstable();
    let reach = q * (s.len() as f64) - 1e-9;
    let mut at = 0.0;
    for &v in &s { at += 1.0; if at >= reach { return Some(v); } }
    s.last().copied()
}

fn mode_samples(samples: &[Sample], metric: Metric, target: ScratchTarget) -> impl Iterator<Item = (&Sample, u64)> {
    samples.iter().filter(move |s| ScratchBook::same_mode(s, metric, target)).filter_map(move |s| s.used(metric).map(|u| (s, u)))
}
fn leased_slot_uses(row: &BookRow) -> impl Iterator<Item = &SlotUse> {
    row.samples.iter().filter(|s| s.scratch_target == Some(ScratchTarget::LeasedSlot)).filter_map(|s| s.slot_use.as_ref())
}

impl ScratchBook {
    pub fn new(policy: BookPolicy) -> Self { Self { policy, rows: BTreeMap::new(), slots: BTreeMap::new(), tmp_full: BTreeMap::new(), learned: 0 } }

    /// A kind's rows, one per node it ran on.
    fn kind_rows<'a>(&'a self, project: &'a str, repo: &'a str, kind: &'a str) -> impl Iterator<Item = &'a BookRow> + 'a {
        self.rows.range((project.to_owned(), repo.to_owned(), kind.to_owned(), String::new())..)
            .take_while(move |((p, r, k, _), _)| p == project && r == repo && k == kind).map(|(_, row)| row)
    }

    pub fn learn(&mut self, key: KindKey, sample: Sample) { self.learn_sample(key, sample, false); }
    pub(crate) fn learn_terminal(&mut self, key: KindKey, sample: Sample) { self.learn_sample(key, sample, true); }

    fn learn_sample(&mut self, key: KindKey, sample: Sample, terminal: bool) {
        let cap = self.policy.meter_runs.max(self.policy.learned_claim_runs).max(1);
        self.learned += 1;
        let seen = self.learned;
        if let Some(u) = sample.slot_use.as_ref().filter(|_| sample.scratch_target == Some(ScratchTarget::LeasedSlot)) {
            let last = self.slots.entry((key.project.clone(), key.repo.clone(), u.host.clone(), u.index)).or_insert_with(|| u.clone());
            if u.at_ms >= last.at_ms { *last = u.clone(); }
        }
        if let Some(t) = sample.tmp.filter(|t| t.full) {
            self.learn_tmp_full(&key, t);
        }
        let row = self.rows.entry((key.project, key.repo, key.kind, sample.host.clone()))
            .or_insert_with(|| BookRow { family: key.family.clone(), samples: Vec::new(), seen: 0 });
        if key.family.is_some() { row.family = key.family; }
        row.seen = seen;
        if !sample.job_id.is_empty() {
            if let Some(old) = row.samples.iter_mut().find(|s| s.job_id == sample.job_id) {
                // Keep the highest sample until a whole peak arrives. Only a terminal peak can revise a whole peak.
                if let Some(bytes) = sample.memory_bytes {
                    let replace = match old.memory_bytes {
                        None => true,
                        Some(prev) if old.memory_sampled => !sample.memory_sampled || bytes > prev,
                        Some(_) => terminal && !sample.memory_sampled,
                    };
                    if replace { old.memory_bytes = Some(bytes); old.memory_sampled = sample.memory_sampled; }
                }
                old.failed |= sample.failed;
                if terminal {
                    if sample.scratch_bytes.is_some() {
                        old.scratch_bytes = sample.scratch_bytes; old.scratch_peak = sample.scratch_peak; old.scratch_target = sample.scratch_target;
                        old.compiler_use = sample.compiler_use; old.unmetered = sample.unmetered;
                    }
                    if sample.slot_use.is_some() { old.slot_use = sample.slot_use; }
                    if sample.tmp.is_some() { old.tmp = sample.tmp; }
                    if sample.cargo.is_some() { old.cargo = sample.cargo; }
                }
                return;
            }
        }
        row.samples.push(sample);
        if row.samples.len() > cap { row.samples.drain(0..(row.samples.len() - cap)); }
        while self.rows.len() > self.policy.meter_max_rows.max(1) {
            let Some(oldest) = self.rows.iter().min_by_key(|(_, r)| r.seen).map(|(k, _)| k.clone()) else { break };
            self.rows.remove(&oldest);
        }
    }

    /// Whether the runs the book keeps of `key`'s program in this repo, NO_CARGO_RUNS at least, never used the build folder
    /// they were given. One of them that did says a next one may too.
    pub fn starts_no_cargo(&self, key: &KindKey) -> bool {
        let said: Vec<bool> = self.rows.range((key.project.clone(), key.repo.clone(), String::new(), String::new())..)
            .take_while(|((p, r, _, _), _)| *p == key.project && *r == key.repo)
            .filter(|(_, row)| key.family.is_some() && row.family == key.family)
            .flat_map(|(_, row)| row.samples.iter().filter_map(|s| s.cargo)).collect();
        said.len() >= NO_CARGO_RUNS && !said.contains(&true)
    }

    /// A run of `key`'s kind filled its RAM tmp; learned apart from its sample, as an attempt that ran again teaches no other.
    pub(crate) fn learn_tmp_full(&mut self, key: &KindKey, t: TmpUse) {
        let last = self.tmp_full.entry((key.project.clone(), key.repo.clone(), key.kind.clone())).or_insert(t);
        if t.at_ms >= last.at_ms { *last = t; }
        while self.tmp_full.len() > self.policy.meter_max_rows.max(1) {
            let Some(oldest) = self.tmp_full.iter().min_by_key(|(_, t)| t.at_ms).map(|(k, _)| k.clone()) else { break };
            self.tmp_full.remove(&oldest);
        }
    }

    /// What a kind's runs say of its tmp (job_tmp::choose): the most its kept RAM tmps held, the most
    /// job_tmp::MEASURED_RUNS or more of its kept runs were read to need wherever their tmp was (both with
    /// placement.learned_scratch on), and the size of one it filled no more than `hold_ms` ago.
    pub fn tmp_learned(&self, project: &str, repo: &str, kind: &str, now_ms: u64, hold_ms: u64) -> Learned {
        let filled = self.tmp_full.get(&(project.to_owned(), repo.to_owned(), kind.to_owned())).filter(|t| now_ms.saturating_sub(t.at_ms) < hold_ms);
        let tmps = || self.kind_rows(project, repo, kind).flat_map(|r| &r.samples).filter_map(|s| s.tmp).filter(|_| self.policy.learned_scratch);
        let peak_bytes = tmps().filter(|t| t.size_bytes > 0).map(|t| t.peak_bytes).max();
        let measured_bytes = tmps().map(|t| t.peak_bytes).max().filter(|_| tmps().count() >= crate::job_tmp::MEASURED_RUNS);
        Learned { peak_bytes, filled_mb: filled.map(|t| t.size_bytes / MIB), measured_bytes }
    }

    pub fn same_mode(sample: &Sample, metric: Metric, target: ScratchTarget) -> bool {
        metric != Metric::ScratchBytes || sample.scratch_target.unwrap_or(ScratchTarget::ColdRoom) == target
    }

    fn learned_on(&self, m: Metric) -> bool { match m { Metric::MemoryBytes => self.policy.learned_memory, Metric::ScratchBytes => self.policy.learned_scratch } }
    fn prior_on(&self, m: Metric) -> bool { match m { Metric::MemoryBytes => self.policy.memory_family_prior, Metric::ScratchBytes => self.policy.scratch_family_prior } }

    fn kind_peak(&self, project: &str, repo: &str, kind: &str, metric: Metric, target: ScratchTarget) -> (Option<u64>, bool) {
        if !self.learned_on(metric) { return (None, false); }
        let (mut peak, mut witnessed) = (None, false);
        for (s, used) in self.kind_rows(project, repo, kind).flat_map(|r| mode_samples(&r.samples, metric, target)) {
            witnessed |= metric == Metric::ScratchBytes && s.own_scratch_witness();
            if peak.is_none_or(|p| used > p) { peak = Some(used); }
        }
        (peak, witnessed)
    }

    /// A kind's measured memory peak on the nodes of one node class (`hosts`): the most memory its measured runs there held and how many runs those were.
    pub fn memory_peak_on(&self, key: &KindKey, hosts: &[&str]) -> Option<(usize, u64)> {
        let mut runs = 0;
        let mut peak = None;
        for row in self.kind_rows(&key.project, &key.repo, &key.kind) {
            for s in &row.samples {
                let Some(used) = s.memory_bytes.filter(|&b| b > 0).filter(|_| !s.unmetered && hosts.contains(&s.host.as_str())) else { continue };
                runs += 1;
                if peak.is_none_or(|p| used > p) { peak = Some(used); }
            }
        }
        peak.filter(|_| runs > 0).map(|p| (runs, p))
    }

    /// A kind's measured scratch end use at the percentile its family prior uses (FAMILY_QUANTILE), over its own metered
    /// runs tagged with `target`'s custody mode on any node: the basis a live job of the kind is charged by (engine unpaid_disk,
    /// placement.disk_claim_credits_written). None with no such run, or with placement.learned_scratch off.
    pub fn kind_p90(&self, key: &KindKey, target: ScratchTarget) -> Option<u64> {
        if !self.learned_on(Metric::ScratchBytes) { return None; }
        // Tagged runs only: an untagged legacy reading (same_mode reads it as cold) says nothing of its custody mode.
        let runs: Vec<u64> = self.kind_rows(&key.project, &key.repo, &key.kind)
            .flat_map(|r| mode_samples(&r.samples, Metric::ScratchBytes, target))
            .filter(|(s, used)| s.scratch_target == Some(target) && !s.unmetered && *used > 0).map(|(_, used)| used).collect();
        quantile_u64(&runs, FAMILY_QUANTILE)
    }

    /// What a build of `key` from nothing writes, by `rule`: its own kind's largest such run, else the percentile of its
    /// program family's in this repo, else of all of this repo's, under the same compiler use. None when the kind has only
    /// runs over a warm slot (its room and whole slot stand, `admission_scratch`), when too few runs say, or with
    /// placement.learned_scratch off; placement.scratch_family_prior off keeps the kind's own alone.
    pub(crate) fn net_scratch(&self, key: &KindKey, compiler_use: CompilerUse, rule: &NetRule) -> Option<NetScratch> {
        if !self.learned_on(Metric::ScratchBytes) { return None; }
        let own = || self.kind_rows(&key.project, &key.repo, &key.kind).flat_map(|r| r.samples.iter());
        // A land run counts unraised: its figure is also what the land reserve keeps for the next one (`land_need`). A job
        // that never leases writes no slot, so a run into an empty slot says nothing of it.
        let leases = compiler_use == CompilerUse::Rust;
        let charged = |s: &Sample| s.wrote_from_nothing().filter(|_| leases || s.scratch_target == Some(ScratchTarget::ColdRoom)).map(|b| if s.land { b } else { rule.raised(b) });
        if let Some(bytes) = own().filter_map(charged).max() {
            return Some(NetScratch::Kind { bytes, proven: own().filter(|s| s.scratch_peak && charged(s).is_some()).count() >= self.policy.learned_claim_runs });
        }
        if !self.prior_on(Metric::ScratchBytes) || own().any(Sample::own_scratch_witness) { return None; }
        let (mut family, mut repo) = (Vec::new(), Vec::new());
        let rows = self.rows.range((key.project.clone(), key.repo.clone(), String::new(), String::new())..)
            .take_while(|((p, r, _, _), _)| *p == key.project && *r == key.repo);
        for (_, row) in rows {
            let runs = row.samples.iter().filter(|s| (s.compiler_use == Some(CompilerUse::Rust)) == (compiler_use == CompilerUse::Rust));
            let from = repo.len();
            repo.extend(runs.filter_map(Sample::wrote_from_nothing));
            if key.family.is_some() && row.family == key.family { family.extend_from_slice(&repo[from..]); }
        }
        let at = |runs: &[u64], least: usize| (runs.len() >= least).then(|| quantile_u64(runs, rule.percentile as f64 / 100.0)).flatten().map(|b| rule.raised(b));
        at(&family, rule.family_runs).zip(key.family.clone()).map(|(bytes, of)| NetScratch::Prior { bytes, of })
            .or_else(|| at(&repo, rule.repo_runs).map(|bytes| NetScratch::Prior { bytes, of: format!("* of {}/{}", key.project, key.repo) }))
    }

    /// The most a run of `key`'s program held in this repo, its warm slot included, since the next one may build that from
    /// nothing, once `runs` of its runs under the same compiler use were read; None before that. An unmetered run (docker)
    /// says nothing of what it wrote.
    pub(crate) fn family_most(&self, key: &KindKey, compiler_use: CompilerUse, runs: usize) -> Option<u64> {
        key.family.as_ref()?;
        let rust = |cu: Option<CompilerUse>| cu == Some(CompilerUse::Rust);
        let held: Vec<u64> = self.rows.range((key.project.clone(), key.repo.clone(), String::new(), String::new())..)
            .take_while(|((p, r, _, _), _)| *p == key.project && *r == key.repo).filter(|(_, row)| row.family == key.family)
            .flat_map(|(_, row)| row.samples.iter()).filter(|s| !s.unmetered && s.scratch_target.is_some() && rust(s.compiler_use) == rust(Some(compiler_use)))
            .filter_map(|s| s.scratch_bytes).collect();
        held.iter().max().copied().filter(|_| held.len() >= runs)
    }

    pub fn family_peak(&self, family: &str, metric: Metric, target: ScratchTarget) -> Option<(u64, String)> {
        self.family_peak_in_scope(family, metric, target, None)
    }

    fn family_peak_in_scope(&self, family: &str, metric: Metric, target: ScratchTarget, scope: Option<(&str, &str)>) -> Option<(u64, String)> {
        if !self.learned_on(metric) || !self.prior_on(metric) { return None; }
        let (mut witnessed, mut secondary, mut scoped_peak, mut scoped_kinds) = (Vec::new(), Vec::new(), 0u64, BTreeSet::new());
        for ((project, repo, kind, _host), row) in self.rows.iter().filter(|(_, r)| r.family.as_deref() == Some(family)) {
            let (local, mut local_witness) = (scope == Some((project.as_str(), repo.as_str())), false);
            for (s, used) in mode_samples(&row.samples, metric, target).filter(|(s, _)| metric != Metric::MemoryBytes || !s.failed) {
                // Legacy scratch and sampled memory get their own p90 so neither can dilute witnessed runs.
                let tagged = s.scratch_target.is_some();
                match metric {
                    Metric::ScratchBytes if !tagged => secondary.push(used),
                    Metric::MemoryBytes if s.memory_sampled => secondary.push(used),
                    _ => witnessed.push(used),
                }
                if local { scoped_peak = scoped_peak.max(used); local_witness |= tagged && used > 0 && !s.unmetered; }
            }
            // A kind counts once however many nodes it ran on.
            if local_witness { scoped_kinds.insert(kind.as_str()); }
        }
        let mut prior = quantile_u64(&witnessed, FAMILY_QUANTILE);
        if scoped_kinds.len() >= self.policy.scratch_bash_cold_prior_kinds { prior = prior.map(|p| p.min(scoped_peak)); }
        Some((prior.into_iter().chain(quantile_u64(&secondary, FAMILY_QUANTILE)).max()?, family.to_string()))
    }

    pub fn scratch_estimate(&self, project: &str, repo: &str, kind: &str, family: Option<&str>, target: ScratchTarget) -> ScratchEstimate {
        let (own, witnessed) = self.kind_peak(project, repo, kind, Metric::ScratchBytes, target);
        if !witnessed {
            let scope = (target == ScratchTarget::ColdRoom && family == Some("bash") && !project.is_empty()
                && !repo.is_empty() && self.policy.scratch_bash_cold_scoped_prior).then_some((project, repo));
            if let Some((prior, fam)) = family.and_then(|f| self.family_peak_in_scope(f, Metric::ScratchBytes, target, scope)).filter(|(p, _)| own.is_none_or(|o| *p > o)) {
                return ScratchEstimate { bytes: Some(prior), family: Some(fam) };
            }
        }
        ScratchEstimate { bytes: own, family: None }
    }

    /// A job's scratch need past its ask from the book: its kind's own runs, and with `family_prior` its program family's
    /// p90 where its kind has no witnessed run in any custody mode its job may build in. `family_prior` false reads its
    /// kind's runs alone: an ask the submitter stated stands over its family's prior (engine SCRATCH_ASK_STANDS), never
    /// over what its own kind measured.
    pub fn admission_scratch(&self, key: &KindKey, ask_bytes: u64, compiler_use: CompilerUse, family_prior: bool) -> ScratchAdmission {
        let (mut scratch, mut out) = (ask_bytes, ScratchAdmission { need: None, family: None });
        let targets = scratch_targets_for(compiler_use);
        let witnessed = targets.iter().any(|&t| self.kind_peak(&key.project, &key.repo, &key.kind, Metric::ScratchBytes, t).1);
        let family = key.family.as_deref().filter(|_| family_prior && !witnessed);
        for target in targets {
            let est = self.scratch_estimate(&key.project, &key.repo, &key.kind, family, target);
            if let Some(obs) = est.bytes.filter(|&b| b > scratch) { scratch = obs; out = ScratchAdmission { need: Some(obs), family: est.family }; }
        }
        out
    }

    /// A slot reads warm by what the node itself holds, when its probe read its idle slots (`idle`, the probe's
    /// `slot_idle` lines beside the free space it read): the bytes its last exit left, which the node drops before a
    /// lease or any gc removal touches the slot. A later exit supersedes even a positive probe, including when it
    /// discarded the slot. Without a probe or with a later exit, the book's latest exit must have kept the slot whole,
    /// no more than `fresh_ms` ago and after `not_before_ms` (the node's last gc pass, or this fabd's start +
    /// node.gc_timeout_s).
    #[allow(clippy::too_many_arguments)]
    pub fn scratch_need_on(&self, key: &KindKey, host: &str, slots: &[u64], ask: u64, cold: u64, now_ms: u64, fresh_ms: u64, not_before_ms: u64, idle: Option<&IdleSlots>) -> Option<WarmNeed> {
        let terms = self.slot_terms(key, host)?;
        let mut worst: Option<WarmNeed> = None;
        for &slot in slots {
            let last = self.slots.get(&(key.project.clone(), key.repo.clone(), host.to_owned(), slot));
            let held = match idle {
                Some(probe) if last.is_none_or(|l| l.at_ms <= probe.at_ms) => *probe.bytes.get(&slot)?,
                _ => last.filter(|l| l.kept && l.at_ms > not_before_ms && now_ms.saturating_sub(l.at_ms) <= fresh_ms)?.exit_bytes?,
            };
            let need = terms.need(ask, cold, held, held);
            if worst.is_none_or(|w| need > w.need) { worst = Some(WarmNeed { need, slot, held }); }
        }
        worst.filter(|w| w.need < cold)
    }

    pub fn slot_terms(&self, key: &KindKey, host: &str) -> Option<SlotTerms> {
        if !self.policy.learned_scratch { return None; }
        let own: Vec<&SlotUse> = self.kind_rows(&key.project, &key.repo, &key.kind).flat_map(leased_slot_uses).collect();
        let room = own.iter().filter_map(|u| u.room_bytes).max();
        let growth_of = |here: bool| own.iter().filter(|u| (!here || u.host == host) && u.lease_bytes.is_some_and(|b| b > 0))
            .filter_map(|u| Some(u.exit_bytes?.saturating_sub(u.lease_bytes?))).max();
        let growth = growth_of(true).or_else(|| growth_of(false));
        let full_of = |here: bool| own.iter().filter(|u| !here || u.host == host).filter_map(|u| u.exit_bytes).max();
        let full = full_of(true).or_else(|| full_of(false)).unwrap_or(0);
        if let (Some(room), Some(growth)) = (room, growth) { return Some(SlotTerms { room, growth, full }); }
        let family = self.family_terms(key)?;
        Some(SlotTerms { room: family.room.max(room.unwrap_or(0)), growth: family.growth, full: family.full.max(full) })
    }

    /// The warm terms of `key`'s program family at the percentile its cold prior uses (FAMILY_QUANTILE), under the same
    /// switch (placement.scratch_family_prior): most of the queue is one-off `bash -c` commands, each its own kind with
    /// no run to read. A slot's size is its repo's, so the family's warm runs in this repo speak first, those of any
    /// repo only when it has none.
    fn family_terms(&self, key: &KindKey) -> Option<SlotTerms> {
        let family = key.family.as_deref().filter(|_| self.policy.scratch_family_prior)?;
        let warm = |here: bool| -> Vec<(u64, u64, u64)> {
            self.rows.iter().filter(|((p, r, _, _), row)| row.family.as_deref() == Some(family) && (!here || (*p == key.project && *r == key.repo)))
                .flat_map(|(_, row)| leased_slot_uses(row)).filter_map(|u| {
                    let (lease, exit) = (u.lease_bytes.filter(|&b| b > 0)?, u.exit_bytes?);
                    Some((u.room_bytes?, exit.saturating_sub(lease), exit))
                }).collect()
        };
        let runs = Some(warm(true)).filter(|w| !w.is_empty()).unwrap_or_else(|| warm(false));
        let at = |of: fn(&(u64, u64, u64)) -> u64| quantile_u64(&runs.iter().map(of).collect::<Vec<_>>(), FAMILY_QUANTILE);
        Some(SlotTerms { room: at(|r| r.0)?, growth: at(|r| r.1)?, full: at(|r| r.2)? })
    }

    /// A job's memory need past its ask from the book.
    ///
    /// `family_prior` false reads its kind's runs alone: an ask the submitter stated stands over its family's prior
    /// (engine MEMORY_ASK_STANDS), never over what its own kind measured, as admission_scratch reads a stated scratch ask.
    pub fn admission_memory(&self, key: &KindKey, ask_bytes: u64, family_prior: bool) -> ScratchAdmission {
        let family = key.family.as_deref().filter(|_| family_prior);
        self.admission_memory_over(key, ask_bytes, family.and_then(|f| self.family_peak(f, Metric::MemoryBytes, ScratchTarget::ColdRoom)))
    }

    /// The memory prior of a job that runs `programs`: the most any of them was measured to need (family_peak), never
    /// under `unseen` bytes (job.kinds memory_gb) while one of them has no run in the book or could not be read,
    /// since that one may be the work. With the default it is named MEMORY_UNSEEN. None when the prior is switched off, or
    /// with nothing known and `unseen` 0.
    pub fn programs_memory(&self, programs: &Programs, unseen: u64) -> Option<(u64, String)> {
        if !self.learned_on(Metric::MemoryBytes) || !self.prior_on(Metric::MemoryBytes) { return None; }
        let known: Vec<(u64, String)> = programs.names.iter().filter_map(|p| self.family_peak(p, Metric::MemoryBytes, ScratchTarget::ColdRoom)).collect();
        let whole = !programs.unread && !known.is_empty() && known.len() == programs.names.len();
        let default = (!whole && unseen > 0).then(|| (unseen, MEMORY_UNSEEN.to_owned()));
        known.into_iter().max_by_key(|(bytes, _)| *bytes).into_iter().chain(default).reduce(|a, b| if b.0 > a.0 { b } else { a })
    }

    /// `admission_memory` over a prior already read: its family's p90, or `programs_memory`.
    pub fn admission_memory_over(&self, key: &KindKey, ask_bytes: u64, prior: Option<(u64, String)>) -> ScratchAdmission {
        let (peak, floor, sampled_runs) = self.kind_memory(key);
        let own = self.policy.memory_own_sampled_runs;
        let measured = floor.filter(|_| peak.is_none() && own > 0 && sampled_runs >= own).map(|f| {
            let room = f.saturating_mul(100 + self.policy.memory_own_headroom_pct) / 100;
            prior.as_ref().map_or(f, |(p, _)| room.min(*p).max(f))
        });
        let (known, family) = match peak.or(measured) {
            Some(p) => (Some(p), None),
            None => prior.map_or((None, None), |(p, fam)| (Some(p), Some(fam))),
        };
        let (need, family) = match (known, floor) {
            (Some(k), Some(f)) if f >= k => (f, None),
            (Some(k), _) => (k, family),
            (None, Some(f)) => (f, None),
            (None, None) => return ScratchAdmission { need: None, family: None },
        };
        if need > ask_bytes { ScratchAdmission { need: Some(need), family } } else { ScratchAdmission { need: None, family: None } }
    }

    /// A kind's memory readings in the book (placement.learned_memory): the largest whole peak its runs reported, the
    /// largest sampled reading (`Sample::memory_sampled`), apart, and how many metered runs read a sampled figure over 0.
    fn kind_memory(&self, key: &KindKey) -> (Option<u64>, Option<u64>, usize) {
        if !self.learned_on(Metric::MemoryBytes) { return (None, None, 0); }
        let (mut peak, mut floor, mut sampled_runs) = (None, None, 0);
        for s in self.kind_rows(&key.project, &key.repo, &key.kind).flat_map(|r| r.samples.iter()) {
            let Some(used) = s.memory_bytes else { continue };
            if s.memory_sampled && used > 0 && !s.unmetered { sampled_runs += 1; }
            let most = if s.memory_sampled { &mut floor } else { &mut peak };
            if most.is_none_or(|m| used > m) { *most = Some(used); }
        }
        (peak, floor, sampled_runs)
    }

    /// The largest scratch end use the book holds of a land run, on any node and in any custody mode,
    /// with its kind id: what `fab.land_disk_reserve_gb` keeps for the next land (JobEngine::land_disk_reserve_on). A leased run counts
    /// its whole slot, so a land whose slot is gone still fits. Measured runs only, never a family prior; None before the
    /// first, or with placement.learned_scratch off.
    pub fn land_need(&self) -> Option<(u64, &str)> {
        if !self.policy.learned_scratch { return None; }
        self.rows.iter().filter_map(|((_, _, kind, _), row)| Some((row.samples.iter().filter(|s| s.land).filter_map(|s| s.scratch_bytes).filter(|&b| b > 0).max()?, kind.as_str())))
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(a.1)))
    }

    pub fn samples_for(&self, project: &str, repo: &str, kind: &str) -> Vec<Sample> {
        self.kind_rows(project, repo, kind).flat_map(|r| r.samples.iter().cloned()).collect()
    }

    pub fn knows_scratch(&self, key: &KindKey, compiler_use: CompilerUse) -> bool {
        self.kind_rows(&key.project, &key.repo, &key.kind).any(|r| r.samples.iter().any(|s| s.scratch_bytes.is_some()))
            || scratch_targets_for(compiler_use).into_iter()
                .any(|t| self.scratch_estimate(&key.project, &key.repo, &key.kind, key.family.as_deref(), t).bytes.is_some())
    }
}

pub fn prior_samples(doc: &Value) -> Vec<(u64, KindKey, Sample)> {
    let Some(rows) = doc.get("rows").and_then(Value::as_object).filter(|_| doc.get("v").and_then(Value::as_u64) == Some(1)) else { return Vec::new() };
    let mut seeds: Vec<(f64, KindKey, Sample)> = Vec::new();
    for row in rows.values() {
        let (Some(project), Some(repo), Some(kind)) = (jstr(row, "project"), jstr(row, "repo"), jstr(row, "kind")) else { continue };
        let family = jstr(row, "family").map(str::to_owned);
        for s in row.get("samples").and_then(Value::as_array).into_iter().flatten() {
            let Some(scratch) = s.get("used").and_then(|u| u.get("scratch_bytes")).and_then(Value::as_f64).filter(|b| b.is_finite() && *b >= 0.0) else { continue };
            let unmetered = s.get("unmetered").and_then(Value::as_array).is_some_and(|a| a.iter().any(Value::is_string));
            seeds.push((s.get("at").and_then(Value::as_f64).unwrap_or(0.0),
                KindKey { project: project.to_owned(), repo: repo.to_owned(), kind: kind.to_owned(), family: family.clone(), tests: None },
                Sample { job_id: jstr(s, "job").unwrap_or_default().to_owned(), memory_bytes: None, memory_sampled: false,
                    scratch_bytes: Some(scratch as u64), scratch_peak: false, compiler_use: jstr(s, "compiler_use").and_then(|c| CompilerUse::parse(c).ok()),
                    scratch_target: jstr(s, "scratch_target").and_then(ScratchTarget::parse),
                    unmetered, failed: false, slot_use: None, tmp: None, host: jstr(row, "node").unwrap_or_default().to_owned(), land: false, cargo: None }));
        }
    }
    seeds.sort_by(|a, b| a.0.total_cmp(&b.0));
    seeds.into_iter().map(|(at, key, sample)| ((at.max(0.0) * 1000.0) as u64, key, sample)).collect()
}

pub fn scratch_targets_for(compiler_use: CompilerUse) -> Vec<ScratchTarget> {
    if compiler_use == CompilerUse::Rust { vec![ScratchTarget::ColdRoom, ScratchTarget::LeasedSlot] }
    else { vec![ScratchTarget::ColdRoom] }
}

pub fn need_words(metric: Metric, ask: u64, need: u64, family: Option<&str>) -> String {
    let (name, use_label, switch) = match metric {
        Metric::MemoryBytes => ("memory", "peak", "memory"),
        Metric::ScratchBytes => ("scratch", "end occupancy", "scratch"),
    };
    if need <= ask { return format!("{name} ask"); }
    if family == Some(MEMORY_UNSEEN) { return format!("{name} need (the book has no run of a program it runs: job.kinds memory_gb)"); }
    if let Some(fam) = family {
        let why = if metric == Metric::ScratchBytes { "its kind has no witnessed run in any custody mode it may build in" }
            else { "its kind's own runs do not yet measure it, placement.memory_own_sampled_runs" };
        return format!("{name} need (its program family `{fam}`'s p90 {use_label}: {why}, placement.{switch}_family_prior)");
    }
    format!("{name} need (its kind's learned {use_label}, placement.learned_{switch})")
}

// Whole scratch asks, written-credit provenance, dry-run-only GC claim preview
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskClaimPolicy {
    pub learned_scratch: bool, pub disk_claims: bool, pub disk_claims_written: bool,
    pub gc_fill_pct: u64,
    pub min_free_gb: u64, pub expected_disk_gb: u64, pub admission_reserve_bytes: u64,
}

pub const DEFAULT_NODE_EXPECTED_DISK_GB: u64 = 16;

pub const DEFAULT_ADMISSION_RESERVE_BYTES: u64 = 1 << 30;

impl Default for DiskClaimPolicy {
    fn default() -> Self {
        Self { learned_scratch: true, disk_claims: true, disk_claims_written: true, gc_fill_pct: 85, min_free_gb: crate::DEFAULT_NODE_MIN_FREE_GB, expected_disk_gb: DEFAULT_NODE_EXPECTED_DISK_GB, admission_reserve_bytes: DEFAULT_ADMISSION_RESERVE_BYTES }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcFillEvaluation {
    pub observed_pct: u64, pub baseline_eff_pct: u64, pub claim_eff_pct: u64,
    pub active_eff_pct: u64, pub claim_preview_only: bool, pub preview_note: Option<String>, pub triggers_fill: bool,
}

pub fn evaluate_gc_fill(used_kib: u64, avail_kib: i64, fill_pct: u64, floor_mb: u64, claimed_mb: u64, dry: bool) -> Option<GcFillEvaluation> {
    let total = (used_kib as i128) + (avail_kib as i128);
    if total <= 0 { return None; }
    let line = |mb: u64| if mb == 0 { fill_pct } else {
        let p = ((total - (mb as i128) * 1024) * 100) / total;
        if p < 1 { 1 } else { (p as u64).min(fill_pct) }
    };
    let observed_pct = if used_kib == 0 { 0 } else { (((used_kib as i128) * 100 + total - 1) / total) as u64 };
    let (baseline_eff_pct, claim_eff_pct) = (line(floor_mb), line(floor_mb.saturating_add(claimed_mb)));
    let (active_eff_pct, claim_preview_only, preview_note) = if dry && claim_eff_pct < baseline_eff_pct {
        (claim_eff_pct, true, Some(format!("fill: claim-adjusted {claim_eff_pct}% line is preview-only ({floor_mb} MB placement floor + {claimed_mb} MB claimed; baseline {baseline_eff_pct}%)")))
    } else { (baseline_eff_pct, false, None) };
    Some(GcFillEvaluation { observed_pct, baseline_eff_pct, claim_eff_pct, active_eff_pct, claim_preview_only, preview_note, triggers_fill: observed_pct >= active_eff_pct })
}

// Per-project warm target slot bound (`ci.target_slot_max_gb`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotMaxBound { pub gb: u64, pub setting: &'static str }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotCapDecision { pub slots: u64, pub note: Option<String> }

pub fn parse_target_slot_max_gb(raw: &Value) -> Result<Option<u64>, String> {
    const ERR: &str = "ci.target_slot_max_gb must be a whole number of GiB (0: never emptied) or null for the service's job.target_slot_max_gb";
    match raw { Value::Null => Ok(None), Value::Number(n) => n.as_u64().map(Some).ok_or_else(|| ERR.into()), _ => Err(ERR.into()) }
}

pub fn project_slot_max_gb(project_doc: Option<&Value>, service_default_gb: u64) -> SlotMaxBound {
    let own = project_doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get("target_slot_max_gb"))
        .and_then(|v| parse_target_slot_max_gb(v).ok()).flatten();
    slot_max_gb(own, service_default_gb)
}

/// What a project's Rust jobs compile through the node's compile cache, its config doc's `ci.compile_cache`:
/// `sccache` the crates from outside, `sccache_all` the project's own libraries too, and the same where the doc
/// names nothing; none for `off`. The flag says whether the doc names it.
pub fn project_compile_cache(project_doc: Option<&Value>) -> Option<(&'static str, bool)> {
    match project_doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get("compile_cache")).filter(|w| !w.is_null()) {
        None => Some(("all", false)),
        Some(w) => match w.as_str()? { "sccache" => Some(("outside", true)), "sccache_all" => Some(("all", true)), _ => None },
    }
}

pub fn slot_max_gb(project_override: Option<u64>, service_default_gb: u64) -> SlotMaxBound {
    match project_override {
        Some(gb) => SlotMaxBound { gb, setting: "ci.target_slot_max_gb" },
        None => SlotMaxBound { gb: service_default_gb, setting: "job.target_slot_max_gb" },
    }
}

pub fn slot_cap(target_slots_max: u64, bound: SlotMaxBound, hot_disk_bytes: Option<u64>, hot_floor_mb: Option<u64>) -> SlotCapDecision {
    let cap = target_slots_max.max(1);
    let (Some(disk_bytes), Some(floor_mb)) = (hot_disk_bytes, hot_floor_mb) else { return SlotCapDecision { slots: cap, note: None } };
    if bound.gb == 0 { return SlotCapDecision { slots: cap, note: None }; }
    let fits = (disk_bytes.saturating_sub(floor_mb.saturating_mul(MIB)) / bound.gb.saturating_mul(GIB)).max(1);
    let note = (fits < cap).then(|| format!("fabd-node: warm target slots {fits}, not job.target_slots_max {cap}: {fits} x {} {} fit this node's {:.0}G hot disk above its {floor_mb} MB placement floor", bound.setting, bound.gb, (disk_bytes as f64) / (GIB as f64)));
    SlotCapDecision { slots: cap.min(fits), note }
}
