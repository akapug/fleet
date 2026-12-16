//! Compiler-use classification, per-custody scratch end-use book, whole-ask disk claim
//! accounting, dry-run-only GC claim preview, and per-project warm target slot bounds.
//!
//! Gen3 sources carried: `fabd/compileruse.py`, `fabd/resourceuse.py`, `fabd/executors.py`,
//! `fabd/nodejob.py`, `fabd/policy.py`, `fabd/server.py`, `fabd/engine.py`, `fabd/client.py`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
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

/// `ci.compiler_use_default`: what a job that declares no compiler use runs as. `auto` reads the job's verified
/// source tree, and a tree holding a Cargo workspace (`WORKSPACE_MANIFESTS`) runs as rust, so its build gets a warm
/// target and the compile cache instead of a cold private target in its room (12-09: 141 of 176 fleet-gen5 land gates
/// submitted with no --compiler-use built 18-51 GB cold targets each). `none` is the old behaviour.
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

fn tokenize_shell(script: &str) -> Option<Vec<(String, bool)>> {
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

fn split_shell_commands(script: &str) -> Option<Vec<Vec<String>>> {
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
    // `sh -c SCRIPT $0 ARGS...`: the script reads ARGS as its `$@`, as `sh script.sh ARGS...` does (task/13559).
    else if let Some((_, after)) = strip_env_prefix(rest, cfg).and_then(|r| shell_script(r, cfg)) { visit_target_flags(after.get(1..).unwrap_or_default(), &[], true, &mut visit); }
    else if prog == "cross" || has(&cfg.wrapped_programs, prog) || (build_kind && !has(&cfg.shell_programs, prog)) { visit_target_flags(args, &[], true, &mut visit); }
}

pub(crate) fn visit_script_rust_targets(script: &str, cfg: &CompilerUseCatalog, mut visit: impl FnMut(&str)) {
    // The compiler classifier's words are not a shell interpreter. Avoid constructs that make
    // data look like commands to a lexer (heredocs and substitutions), rather than guessing.
    if script.contains(['`', '\0']) || ["<<", "$(", "<(", ">("].iter().any(|p| script.contains(p)) { return; }
    let Some(cmds) = split_shell_commands(script) else { return; };
    for cmd in cmds {
        let argv: Vec<_> = cmd.iter().map(String::as_str).skip_while(|w| is_shell_prefix(w, true)).collect();
        visit_rust_targets(&argv, cfg, false, &mut visit);
    }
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
        Some(manifest) if compiler_use == CompilerUse::None => Ok(workspace_rust(manifest)),
        _ => Ok(Classification { compiler_use, notes }),
    }
}

pub fn client_compiler_note_line(compiler_note: Option<&str>, quiet: bool) -> Option<&str> {
    if quiet { None } else { compiler_note.filter(|s| !s.is_empty()) }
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
    pub job_id: String, pub memory_bytes: Option<u64>, pub scratch_bytes: Option<u64>,
    /// `Some(None)` is a recorded none request, never a classifier's default.
    pub compiler_use: Option<CompilerUse>, pub scratch_target: Option<ScratchTarget>,
    pub unmetered: bool,
    /// A leased-slot run's room and slot, apart (the lookup's `slot-v2`): what `scratch_need_on` charges a node.
    pub slot_use: Option<SlotUse>,
    /// The node it ran on ("" unknown): a kind keeps its last runs per node, as gen3's book keeps a row per node.
    pub host: String,
    /// Its job took the land reserve (JobEngine::land_reserve_job): a run `land_need` reads.
    pub land: bool,
}

/// One leased-slot run on `host` in its repo's slot `index`, ended at `at_ms`: its room's end occupancy (the scratch reading less the slot at
/// exit), and its slot as leased and at exit; `kept` when the exit trim left the slot whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotUse { pub host: String, pub index: u64, pub room_bytes: Option<u64>, pub lease_bytes: Option<u64>, pub exit_bytes: Option<u64>, pub kept: bool, pub at_ms: u64 }

impl Sample {
    fn used(&self, m: Metric) -> Option<u64> { match m { Metric::MemoryBytes => self.memory_bytes, Metric::ScratchBytes => self.scratch_bytes } }

    fn own_scratch_witness(&self) -> bool {
        self.scratch_target.is_some() || (self.compiler_use == Some(CompilerUse::None) && !self.unmetered)
    }
}

/// A node's scratch need under the cold figure, over the warm slot the next lease there takes (`ScratchBook::scratch_need_on`):
/// the bytes it needs past that slot, the slot's index, and what it held as its latest run released it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmNeed { pub need: u64, pub slot: u64, pub held: u64 }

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
        let held = held.min(lease);
        let refill = lease - held;
        self.room.saturating_add(self.growth.saturating_add(refill).max(self.full.saturating_sub(held))).max(ask).min(cold)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindKey { pub project: String, pub repo: String, pub kind: String, pub family: Option<String> }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookPolicy {
    pub learned_memory: bool, pub learned_scratch: bool,
    pub memory_family_prior: bool, pub scratch_family_prior: bool,
    /// gen3 placement.meter_runs and placement.learned_claim_runs: a kind keeps the larger number of its last runs on
    /// each node (resourceuse.py learn `retained`).
    pub meter_runs: usize, pub learned_claim_runs: usize,
    /// gen3 placement.meter_max_rows: the (kind, node) rows the book keeps, the longest unlearned going first.
    pub meter_max_rows: usize,
    pub scratch_bash_cold_scoped_prior: bool,
    pub scratch_bash_cold_prior_kinds: usize,
}

impl Default for BookPolicy {
    fn default() -> Self {
        Self { learned_memory: true, learned_scratch: true, memory_family_prior: true, scratch_family_prior: true,
            meter_runs: 3, learned_claim_runs: 3, meter_max_rows: 512, scratch_bash_cold_scoped_prior: true, scratch_bash_cold_prior_kinds: 3 }
    }
}

pub(crate) const BASH_COLD_SCOPE: &str = "placement.scratch_bash_cold_scoped_prior";
pub(crate) const BASH_COLD_KINDS: &str = "placement.scratch_bash_cold_prior_kinds";

pub(crate) fn parse_bash_cold_kinds(value: &Value) -> Result<usize, String> {
    value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n >= 1)
        .ok_or_else(|| format!("policy.{BASH_COLD_KINDS} must be an integer >= 1"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchEstimate { pub bytes: Option<u64>, pub family: Option<String> }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchAdmission { pub need: Option<u64>, pub family: Option<String> }

/// One kind's runs on one node; `seen` orders the rows by when each last learned a run (meter_max_rows).
#[derive(Debug, Clone)]
struct BookRow { family: Option<String>, samples: Vec<Sample>, seen: u64 }

/// (project, repo, kind id, node): gen3's row key less its executor, which a gen5 node name already names.
type RowKey = (String, String, String, String);

/// `slots`: each warm slot's latest exit by (project, repo, node, index), whichever kind ran in it. A row keeps a kind's
/// last few runs, so the runs of one kind in one slot pushed out its reading of another.
#[derive(Debug, Clone)]
pub struct ScratchBook { pub policy: BookPolicy, rows: BTreeMap<RowKey, BookRow>, slots: BTreeMap<(String, String, String, u64), SlotUse>, learned: u64 }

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
    pub fn new(policy: BookPolicy) -> Self { Self { policy, rows: BTreeMap::new(), slots: BTreeMap::new(), learned: 0 } }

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
        let row = self.rows.entry((key.project, key.repo, key.kind, sample.host.clone()))
            .or_insert_with(|| BookRow { family: key.family.clone(), samples: Vec::new(), seen: 0 });
        if key.family.is_some() { row.family = key.family; }
        // A terminal update of a run the row holds touches the row too (gen3 Book.learn stamps the row's seen on every
        // learn), so a row still being learned is never the one meter_max_rows drops.
        row.seen = seen;
        if !sample.job_id.is_empty() {
            if let Some(old) = row.samples.iter_mut().find(|s| s.job_id == sample.job_id) {
                if terminal {
                    if sample.memory_bytes.is_some() { old.memory_bytes = sample.memory_bytes; }
                    if sample.scratch_bytes.is_some() {
                        old.scratch_bytes = sample.scratch_bytes; old.scratch_target = sample.scratch_target;
                        old.compiler_use = sample.compiler_use; old.unmetered = sample.unmetered;
                    }
                    if sample.slot_use.is_some() { old.slot_use = sample.slot_use; }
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

    pub fn peak(&self, project: &str, repo: &str, kind: &str, metric: Metric, target: ScratchTarget) -> Option<u64> {
        self.kind_peak(project, repo, kind, metric, target).0
    }

    /// A running non-slot attempt may use only a measured median. Missing/legacy custody,
    /// unmetered and zero readings cannot justify shrinking a reservation.
    pub(crate) fn cold_family_median(&self, family: &str) -> Option<u64> {
        let samples: Vec<_> = self.rows.values().filter(|row| row.family.as_deref() == Some(family))
            .flat_map(|row| mode_samples(&row.samples, Metric::ScratchBytes, ScratchTarget::ColdRoom))
            .filter(|(s, used)| s.scratch_target.is_some() && !s.unmetered && *used > 0)
            .map(|(_, used)| used).collect();
        quantile_u64(&samples, 0.5)
    }

    pub fn family_peak(&self, family: &str, metric: Metric, target: ScratchTarget) -> Option<(u64, String)> {
        self.family_peak_in_scope(family, metric, target, None)
    }

    fn family_peak_in_scope(&self, family: &str, metric: Metric, target: ScratchTarget, scope: Option<(&str, &str)>) -> Option<(u64, String)> {
        if !self.learned_on(metric) || !self.prior_on(metric) { return None; }
        let (mut witnessed, mut legacy, mut scoped_peak, mut scoped_kinds) = (Vec::new(), Vec::new(), 0u64, BTreeSet::new());
        for ((project, repo, kind, _host), row) in self.rows.iter().filter(|(_, r)| r.family.as_deref() == Some(family)) {
            let (local, mut local_witness) = (scope == Some((project.as_str(), repo.as_str())), false);
            for (s, used) in mode_samples(&row.samples, metric, target) {
                // Only positive custody can promote a different kind's run. Untagged none remains legacy here.
                let tagged = s.scratch_target.is_some();
                if metric == Metric::ScratchBytes && !tagged { legacy.push(used); } else { witnessed.push(used); }
                if local { scoped_peak = scoped_peak.max(used); local_witness |= tagged && used > 0 && !s.unmetered; }
            }
            // A kind counts once however many nodes it ran on.
            if local_witness { scoped_kinds.insert(kind.as_str()); }
        }
        let mut prior = quantile_u64(&witnessed, FAMILY_QUANTILE);
        if scoped_kinds.len() >= self.policy.scratch_bash_cold_prior_kinds { prior = prior.map(|p| p.min(scoped_peak)); }
        Some((prior.into_iter().chain(quantile_u64(&legacy, FAMILY_QUANTILE)).max()?, family.to_string()))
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
    ///
    /// One witnessed mode is enough (12-12): a leased-slot run's figure is its room plus the whole slot before the exit
    /// trim, the any-node `cold` figure scratch_need_on charges, so it bounds that kind's cold-room build too. A Rust job
    /// that always leases (every gen5 land gate) never runs cold, and its cold mode's family prior (44 GB for `cargo
    /// build`, from other kinds) outweighed its own 14 GB runs on every submit.
    pub fn admission_scratch(&self, key: &KindKey, ask_bytes: u64, compiler_use: CompilerUse, has_secrets: bool, family_prior: bool) -> ScratchAdmission {
        let (mut scratch, mut out) = (ask_bytes, ScratchAdmission { need: None, family: None });
        let targets = scratch_targets_for(compiler_use, has_secrets);
        let witnessed = targets.iter().any(|&t| self.kind_peak(&key.project, &key.repo, &key.kind, Metric::ScratchBytes, t).1);
        let family = key.family.as_deref().filter(|_| family_prior && !witnessed);
        for target in targets {
            let est = self.scratch_estimate(&key.project, &key.repo, &key.kind, family, target);
            if let Some(obs) = est.bytes.filter(|&b| b > scratch) { scratch = obs; out = ScratchAdmission { need: Some(obs), family: est.family }; }
        }
        out
    }

    /// The hot disk a lease-possible run of `key` needs on `host` (gen3 80b289d89c / 1b6cf1bd0c, reshaped) when its lease
    /// takes one of `slots` (JobEngine::next_slots): its room plus its slot growth over what that slot holds
    /// (`slot_terms`, `SlotTerms::need`), the most over `slots` when which one is not known yet. None, the cold figure
    /// `cold` (room plus a whole slot), unless every one of them reads warm: its latest exit kept it whole, no more than
    /// `fresh_ms` ago and after `not_before_ms` (the node's last gc pass, or this fabd's start + node.gc_timeout_s), and
    /// the book has warm terms for the job. Slots are the repo's, not the kind's, so any kind's exit reads a slot; a run
    /// in another slot is no credit for it. 12-09: every node was charged one node's run of 53.5 GB, a cold build into an
    /// empty slot, while a warm build there grew its slot by about 1 GB.
    #[allow(clippy::too_many_arguments)]
    pub fn scratch_need_on(&self, key: &KindKey, host: &str, slots: &[u64], ask: u64, cold: u64, now_ms: u64, fresh_ms: u64, not_before_ms: u64) -> Option<WarmNeed> {
        let terms = self.slot_terms(key, host)?;
        let mut worst: Option<WarmNeed> = None;
        for &slot in slots {
            let last = self.slots.get(&(key.project.clone(), key.repo.clone(), host.to_owned(), slot))?;
            if !last.kept || last.at_ms <= not_before_ms || now_ms.saturating_sub(last.at_ms) > fresh_ms { return None; }
            let held = last.exit_bytes?;
            let need = terms.need(ask, cold, held, held);
            if worst.is_none_or(|w| need > w.need) { worst = Some(WarmNeed { need, slot, held }); }
        }
        worst.filter(|w| w.need < cold)
    }

    /// What the book says of a run of `key` on `host` that takes a warm slot (`SlotTerms`): its room (the largest room
    /// reading of its leased runs anywhere), its slot growth over the bytes as leased (its warm leases on `host`, else on
    /// any node: fab placement rebuild wave 2 F, codex 0712c01f, a lease whose kind had warm runs only elsewhere claimed
    /// the cold figure over a slot already holding the bytes), and its own slot at its largest exit (on `host`, else on any
    /// node, so a slot holding less than the kind's own refills up to it: `SlotTerms::need`). A kind with no warm lease
    /// anywhere to read a growth from (bytes as leased > 0) takes its program family's terms (`family_terms`), never under
    /// the room and slot its own runs show. None with neither: the lease claims the cold figure.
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
    /// switch (placement.scratch_family_prior): most of the queue is one-off `bash -c` commands, each its own kind with no
    /// run to read (12-15: 13 such jobs waited on the cold figure). A slot's size is its repo's, so the family's warm runs
    /// in this repo speak first, those of any repo only when it has none.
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

    pub fn admission_memory(&self, key: &KindKey, ask_bytes: u64) -> ScratchAdmission {
        if let Some(own) = self.peak(&key.project, &key.repo, &key.kind, Metric::MemoryBytes, ScratchTarget::ColdRoom) {
            return ScratchAdmission { need: (own > ask_bytes).then_some(own), family: None };
        }
        key.family.as_deref().and_then(|f| self.family_peak(f, Metric::MemoryBytes, ScratchTarget::ColdRoom))
            .filter(|(p, _)| *p > ask_bytes).map_or(ScratchAdmission { need: None, family: None }, |(p, fam)| ScratchAdmission { need: Some(p), family: Some(fam) })
    }

    /// The largest scratch end use the book holds of a run that took the land reserve, on any node and in any custody mode,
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

    /// Whether the book holds any scratch figure for `key`: a measured run of its own in any custody mode (a kind seen
    /// only warm keeps gen3's rule, its ask, for a cold build), or its program family's prior in a mode its job may
    /// build in (scratch_estimate). A kind with none is unseen, the one a fabd must not charge only its ask
    /// (placement.scratch_unseen_floor).
    pub fn knows_scratch(&self, key: &KindKey, compiler_use: CompilerUse, has_secrets: bool) -> bool {
        self.kind_rows(&key.project, &key.repo, &key.kind).any(|r| r.samples.iter().any(|s| s.scratch_bytes.is_some()))
            || scratch_targets_for(compiler_use, has_secrets).into_iter()
                .any(|t| self.scratch_estimate(&key.project, &key.repo, &key.kind, key.family.as_deref(), t).bytes.is_some())
    }
}

/// gen3's resource book as the book's samples, oldest first, each with when gen3 learned it (ms): each row's measured
/// scratch end occupancies under gen3's own key, (project, repo, kind_identity's kind id, the node it ran on) with its
/// program family, the key a gen5 run of the same command learns under (JobEngine::kind_key), so gen3's history and
/// gen5's runs are one book (12-09: on a family skip, one tiny gen5 run of python3.14 put every python3.14 submit on
/// 1 MiB). Cold evidence only: a sample keeps gen3's custody tag but no slot reading (slot_use), so it never nets a warm
/// slot (scratch_need_on), and no memory (gen3 ran placement.learned_memory off). A row with no `node` is the node "".
pub fn gen3_samples(doc: &Value) -> Vec<(u64, KindKey, Sample)> {
    let Some(rows) = doc.get("rows").and_then(Value::as_object).filter(|_| doc.get("v").and_then(Value::as_u64) == Some(1)) else { return Vec::new() };
    let mut seeds: Vec<(f64, KindKey, Sample)> = Vec::new();
    for row in rows.values() {
        let (Some(project), Some(repo), Some(kind)) = (jstr(row, "project"), jstr(row, "repo"), jstr(row, "kind")) else { continue };
        let family = jstr(row, "family").map(str::to_owned);
        for s in row.get("samples").and_then(Value::as_array).into_iter().flatten() {
            let Some(scratch) = s.get("used").and_then(|u| u.get("scratch_bytes")).and_then(Value::as_f64).filter(|b| b.is_finite() && *b >= 0.0) else { continue };
            // gen3 unmetered_of (resourceuse.py:216): the string marks of a list, so only a list naming one is unmetered.
            let unmetered = s.get("unmetered").and_then(Value::as_array).is_some_and(|a| a.iter().any(Value::is_string));
            seeds.push((s.get("at").and_then(Value::as_f64).unwrap_or(0.0),
                KindKey { project: project.to_owned(), repo: repo.to_owned(), kind: kind.to_owned(), family: family.clone() },
                Sample { job_id: jstr(s, "job").unwrap_or_default().to_owned(), memory_bytes: None,
                    scratch_bytes: Some(scratch as u64), compiler_use: jstr(s, "compiler_use").and_then(|c| CompilerUse::parse(c).ok()),
                    scratch_target: jstr(s, "scratch_target").and_then(ScratchTarget::parse),
                    unmetered, slot_use: None, host: jstr(row, "node").unwrap_or_default().to_owned(), land: false }));
        }
    }
    seeds.sort_by(|a, b| a.0.total_cmp(&b.0));
    seeds.into_iter().map(|(at, key, sample)| ((at.max(0.0) * 1000.0) as u64, key, sample)).collect()
}

pub fn scratch_targets_for(compiler_use: CompilerUse, has_secrets: bool) -> Vec<ScratchTarget> {
    if compiler_use == CompilerUse::Rust && !has_secrets { vec![ScratchTarget::ColdRoom, ScratchTarget::LeasedSlot] }
    else { vec![ScratchTarget::ColdRoom] }
}

pub fn need_words(metric: Metric, ask: u64, need: u64, family: Option<&str>) -> String {
    let (name, use_label, switch) = match metric {
        Metric::MemoryBytes => ("memory", "peak", "memory"),
        Metric::ScratchBytes => ("scratch", "end occupancy", "scratch"),
    };
    if need <= ask { return format!("{name} ask"); }
    if let Some(fam) = family {
        let why = if metric == Metric::ScratchBytes { "its kind has no witnessed run in any custody mode it may build in" } else { "its kind has no run of its own" };
        return format!("{name} need (its program family `{fam}`'s p90 {use_label}: {why}, placement.{switch}_family_prior)");
    }
    format!("{name} need (its kind's learned {use_label}, placement.learned_{switch})")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetCustodyInput {
    pub target_record_exists: bool, pub target_record_value: Option<String>, pub leased_slot_path: Option<String>,
    pub room_target_path: String, pub compiler_use: Option<CompilerUse>, pub has_secrets: bool, pub hops_lines: Vec<String>,
}

pub fn resolve_scratch_target(input: &TargetCustodyInput) -> Option<ScratchTarget> {
    if input.target_record_exists {
        if input.leased_slot_path.is_some() { return Some(ScratchTarget::LeasedSlot); }
        return (input.target_record_value.as_deref() == Some(input.room_target_path.as_str())).then_some(ScratchTarget::ColdRoom);
    }
    let cu = input.compiler_use?;
    ((cu != CompilerUse::Rust || input.has_secrets) && input.hops_lines.iter().any(|l| l.starts_with("payload_end "))).then_some(ScratchTarget::ColdRoom)
}

pub fn parse_scratch_target_hops(hops_lines: &[&str], exited: bool) -> Option<ScratchTarget> {
    if !exited { return None; }
    let (mut found, mut seen) = (None, false);
    for (idx, line) in hops_lines.iter().enumerate() {
        if idx >= 32 { return None; }
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let (stamp, extra) = (parts.next().unwrap_or(""), parts.next());
        let ok_stamp = !stamp.is_empty() && !stamp.starts_with('.') && !stamp.ends_with('.')
            && stamp.bytes().filter(|&b| b == b'.').count() <= 1 && stamp.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        if let Some(rest) = name.strip_prefix("scratch-") {
            found = (!seen && extra.is_none() && ok_stamp).then(|| ScratchTarget::parse(rest)).flatten();
            seen = true;
        }
    }
    found
}

// Whole scratch asks, written-credit provenance, dry-run-only GC claim preview
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskClaimPolicy {
    pub learned_scratch: bool, pub disk_claims: bool, pub disk_claims_written: bool,
    pub disk_claims_learned: bool, pub gc_floor_claims: bool, pub gc_fill_pct: u64,
    pub min_free_gb: u64, pub expected_disk_gb: u64, pub admission_reserve_bytes: u64,
}

/// gen3 fabd/defaults.json:221 `node.expected_disk_gb`: what a job's own run is expected to write, on top of
/// node.min_free_gb in the placement floor, and what a kind the scratch book has never seen is charged
/// (placement.scratch_unseen_floor). gen5 had 0 here, so a state root whose fabd.json names none (the live hub's)
/// placed on 25 GB where gen3 placed on 57.
pub const DEFAULT_NODE_EXPECTED_DISK_GB: u64 = 32;

/// gen3 fabd/defaults.json `storage.admission_reserve_bytes` (1 GiB): kept free on a node's hot disk beside
/// node.min_free_gb in the placement floor (executors.py disk_floor). gen5 had 0 here until 12-09.
pub const DEFAULT_ADMISSION_RESERVE_BYTES: u64 = 1 << 30;

impl Default for DiskClaimPolicy {
    fn default() -> Self {
        Self { learned_scratch: true, disk_claims: true, disk_claims_written: true, disk_claims_learned: false, gc_floor_claims: false, gc_fill_pct: 85, min_free_gb: crate::DEFAULT_NODE_MIN_FREE_GB, expected_disk_gb: DEFAULT_NODE_EXPECTED_DISK_GB, admission_reserve_bytes: DEFAULT_ADMISSION_RESERVE_BYTES }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrimDecision { Keep, Empty { setting: &'static str, limit_gb: u64, log_line: String } }

pub fn parse_target_slot_max_gb(raw: &Value) -> Result<Option<u64>, String> {
    const ERR: &str = "ci.target_slot_max_gb must be a whole number of GiB (0: never emptied) or null for the service's job.target_slot_max_gb";
    match raw { Value::Null => Ok(None), Value::Number(n) => n.as_u64().map(Some).ok_or_else(|| ERR.into()), _ => Err(ERR.into()) }
}

/// The bound a job of a project carries: its config doc's `ci.target_slot_max_gb` (gen3 server.py:1551 copies it onto
/// the job's spec, nodejob.slot_max_gb reads it), else the service's `job.target_slot_max_gb`. config.set refuses a doc
/// whose value `parse_target_slot_max_gb` refuses, so one that is there anyway (a hand-written gen3 row) reads as unset.
pub fn project_slot_max_gb(project_doc: Option<&Value>, service_default_gb: u64) -> SlotMaxBound {
    let own = project_doc.and_then(|d| d.get("ci")).and_then(|ci| ci.get("target_slot_max_gb"))
        .and_then(|v| parse_target_slot_max_gb(v).ok()).flatten();
    slot_max_gb(own, service_default_gb)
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

pub fn trim_slot_decision(slot_index: u64, compiler_use: CompilerUse, has_secrets: bool, bound: SlotMaxBound, measure_bound_s: u64, slot_bytes: u64) -> TrimDecision {
    if bound.gb == 0 || measure_bound_s == 0 || compiler_use != CompilerUse::Rust || has_secrets || slot_bytes < bound.gb.saturating_mul(GIB) { return TrimDecision::Keep; }
    TrimDecision::Empty { setting: bound.setting, limit_gb: bound.gb, log_line: format!("fabd-node: warm target slot {slot_index} emptied at exit: {slot_bytes} bytes removed (at or past {} {})", bound.setting, bound.gb) }
}
