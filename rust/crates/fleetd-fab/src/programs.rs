//! The programs a job's argv runs, as the scratch book names them: what its memory and scratch priors are read by.
//!
//! A run teaches one name (Programs::primary) and a submit reads all of them, the most any was measured to need
//! (ScratchBook::programs_prior). What cannot be read (a variable as the program, an unbalanced quote, code on stdin)
//! sets `unread`, which keeps the unseen default under the prior.

use crate::compiler_use::split_shell_commands;
use crate::kind_identity::{command_flag, family_of, is_assign, is_program, is_subword, masked_word, py_space};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::shell::basename;

pub(crate) fn with_home_bins(path: std::ffi::OsString, home: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let Some(home) = home.filter(|h| !h.is_empty()).map(std::path::PathBuf::from) else { return path };
    let mut dirs: Vec<std::path::PathBuf> = std::env::split_paths(&path).collect();
    for rel in [".local/bin", ".elan/bin", ".cargo/bin"] {
        let dir = home.join(rel);
        if !dirs.contains(&dir) { dirs.push(dir); }
    }
    std::env::join_paths(dirs).unwrap_or(path)
}

/// Tools a small computer may well lack while one lent to it has them; the client's list (byname.go) holds the same.
const TOOLS: [&str; 15] = ["cargo", "rustc", "go", "node", "npm", "npx", "pnpm", "yarn", "python", "python3", "pytest", "uv", "just", "make", "ruby"];

/// The tool this command starts with, where no folder a job's PATH names on this computer holds it.
pub(crate) fn tool_not_here<'a>(command: &'a [String], job_path: Option<&str>, workdir: Option<&str>) -> Option<&'a str> {
    use std::os::unix::fs::PermissionsExt;
    let tool = command.first().map(String::as_str).filter(|w| TOOLS.contains(w))?;
    let runs = |dir: std::path::PathBuf| dir.join(tool).metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    // Local execution adds login bins before it applies job overrides. An explicit PATH replaces them all.
    let path = match job_path {
        Some(path) => path.into(),
        None => with_home_bins(std::env::var_os("PATH")?, std::env::var_os("HOME")),
    };
    for dir in std::env::split_paths(&path) {
        // Relative entries (including an empty one) name the job's directory, not fabd's. A future checkout is unknown.
        let dir = if dir.is_absolute() { dir } else { std::path::Path::new(workdir?).join(dir) };
        if runs(dir) { return None; }
    }
    Some(tool)
}

const SHELLS: [&str; 7] = ["sh", "bash", "dash", "zsh", "ksh", "ash", "fish"];
/// Words the shell reads a command after, and those that start none of their own.
const OPENS: [&str; 10] = ["if", "while", "until", "do", "then", "else", "elif", "!", "{", "}"];
const NO_COMMAND: [&str; 9] = ["for", "case", "select", "function", "done", "fi", "esac", "[[", "in"];
/// Builtins and text tools: they run beside a job's work, never as it.
const NAMELESS: &str = "echo printf set cd pushd popd export umask ulimit unset true false : shift trap wait exit return local declare \
    readonly typeset read test [ sleep sed tail head grep egrep fgrep rg awk cut tr sort uniq wc cat tee ls mkdir rm rmdir cp mv ln \
    touch chmod date uname hostname nproc id whoami which type diff cmp stat basename dirname realpath readlink seq kill pkill \
    pgrep ps df du free sha256sum mktemp hash let alias break continue getopts printenv jq perl find xxd od base64 nl tac paste \
    column uptime lscpu sync shopt disown jobs $";
/// Wrappers that take options, then the command they run; timeout and taskset take one operand first.
const RUNNERS: [&str; 14] = ["exec", "time", "nohup", "command", "setsid", "nice", "ionice", "stdbuf", "builtin", "xargs", "chrt", "unbuffer", "timeout", "taskset"];
/// Programs whose own work is no Rust build (compile_no_rust). A Go test may still start cargo itself: it then builds in its
/// job's room, from nothing.
const COMPILES_NO_RUST: [&str; 9] = ["go", "gofmt", "git", "mount", "curl", "tar", "gzip", "zstd", "tsc"];
const FAMILY_WORDS: usize = 3;
const WHOLE_MAX: usize = 160;
const MAX_DEPTH: usize = 4;

/// What a command runs: each program once in the order met, whether part of it could not be read, and the words of each
/// cargo call from its verb on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Programs { pub names: Vec<String>, pub unread: bool, pub(crate) cargo: Vec<Vec<String>> }

impl Programs {
    pub fn of(argv: &[String]) -> Self {
        let mut out = Self::default();
        out.command(&argv.iter().map(String::as_str).collect::<Vec<_>>(), &[], 0);
        // git reads the tree beside nearly every script's work: it names a job only when nothing else does.
        let git = |n: &String| n.split(' ').next() == Some("git");
        if !out.names.iter().all(git) { out.names.retain(|n| !git(n)); }
        out
    }

    /// The one name a run's measured use is filed under: a script file or an inline program first (the most a name can say
    /// of the work), then the compilers, tests before builds, then any other program; the first met of equals.
    pub fn primary(&self) -> Option<&str> {
        self.names.iter().min_by_key(|n| match n.as_str() {
            "cargo test" | "cargo nextest" | "cargo bench" => 1,
            "cargo fmt" | "cargo metadata" | "gofmt" => 5,
            n if n.contains('/') || n.contains(" -c ") || n.ends_with(".sh") || n.ends_with(".py") => 0,
            n if n.starts_with("cargo ") || n == "rustc" => 2,
            n if matches!(n.split(' ').next(), Some("go" | "npm" | "pnpm" | "npx" | "python3")) => 3,
            _ => 4,
        }).map(String::as_str)
    }

    /// Whether `argv` is known to compile no Rust: every program it runs is one of COMPILES_NO_RUST or a text tool, read
    /// inside command substitutions too, and cargo stands nowhere in it. A script, a program not known or a part that
    /// cannot be read says no: a job that may build keeps its warm slot.
    pub(crate) fn compile_no_rust(argv: &[&str]) -> bool {
        if argv.is_empty() || argv.iter().any(|w| ["cargo", "rustc", "`", "-exec", "system("].iter().any(|may| w.contains(may))) { return false; }
        let known = |argv: &[&str]| {
            let programs = Self::of(&argv.iter().map(|w| without_substitutions(w)).collect::<Vec<_>>());
            !programs.unread && programs.names.iter().all(|n| COMPILES_NO_RUST.contains(&n.split(' ').next().unwrap_or_default()))
        };
        known(argv) && argv.iter().all(|w| w.match_indices("$(").all(|(at, _)| substitution(&w[at + 2..]).is_some_and(|script| known(&["sh", "-c", script]))))
    }

    /// The program a command's runs say of it whether it starts cargo (ScratchBook::starts_no_cargo): None when the command
    /// itself names cargo, or a part of it cannot be read.
    pub(crate) fn may_start_cargo(argv: &[String]) -> Option<String> {
        if argv.iter().any(|w| ["cargo", "rustc"].iter().any(|may| w.contains(may))) { return None; }
        let programs = Self::of(argv);
        programs.primary().filter(|_| !programs.unread).map(str::to_owned)
    }

    /// The whole line as one name, its programs in the order met; None when it names none. Past WHOLE_MAX characters the
    /// rest stands as its hash.
    pub fn whole(&self) -> Option<String> {
        let line = self.names.join(" && ");
        (!line.is_empty()).then(|| cut_name(&line))
    }

    fn add(&mut self, name: Option<String>) {
        match name { Some(n) if !self.names.contains(&n) => self.names.push(n), Some(_) => {} None => self.unread = true }
    }

    fn command(&mut self, words: &[&str], functions: &[&str], depth: usize) {
        let Some((program, args)) = unwrapped(words) else { return };
        let name = basename(program);
        let on_path = !program.contains('/') || in_bin(program);
        if NO_COMMAND.contains(&program) || functions.contains(&program) || (on_path && NAMELESS.split_whitespace().any(|n| n == name)) { return; }
        if matches!(program, "source" | ".") {
            if let Some(file) = args.first() { self.add(file_name(file)); }
        } else if SHELLS.contains(&name) {
            self.shell(args, depth);
        } else if let Some(interpreter) = interpreter(name) {
            self.interpreted(interpreter, args, depth);
        } else if !on_path {
            self.add(file_name(program));
        } else if !is_program(name) || name == "eval" {
            self.unread = true;
        } else {
            if let Some(at) = (name == "cargo").then(|| verb_at(args, CARGO_VALUES)) { self.cargo.push(args[at..].iter().map(|w| (*w).to_owned()).collect()); }
            self.add(Some(program_name(name, args)));
        }
    }

    /// A shell's `-c` script, else its script file; neither is a script on stdin.
    fn shell(&mut self, args: &[&str], depth: usize) {
        let (mut i, mut inline) = (0, false);
        while let Some(&a) = args.get(i).filter(|a| a.len() > 1 && a.starts_with(['-', '+'])) {
            if a.starts_with('-') && !a.starts_with("--") && a.contains('n') { return; } // -n reads the script and runs none of it
            inline |= command_flag(a);
            i += if !a.starts_with("--") && a.ends_with(['o', 'O']) { 2 } else { 1 };
        }
        match args.get(i) {
            Some(script) if inline => self.script(script, args.get(i + 2..).unwrap_or_default(), depth + 1),
            Some(file) => self.add(file_name(file)),
            None => self.unread = true,
        }
    }

    /// `operands`: the words after the script's `$0`, which stand where it names them; not in a script with functions, whose own
    /// operands read the same.
    fn script(&mut self, script: &str, mut operands: &[&str], depth: usize) {
        let text = without_heredocs(script);
        let Some(commands) = split_shell_commands(&text).filter(|_| depth <= MAX_DEPTH) else { self.unread = true; return };
        let functions = functions_of(&text);
        if !functions.is_empty() { operands = &[]; }
        for command in commands {
            let words: Vec<String> = command.into_iter().flat_map(|w| with_operands(w, operands)).collect();
            if words.first().is_some_and(|w| w == "shift") { operands = operands.get(1..).unwrap_or_default(); }
            self.command(&words.iter().map(String::as_str).collect::<Vec<_>>(), &functions, depth);
        }
    }

    fn interpreted(&mut self, interpreter: &str, args: &[&str], depth: usize) {
        let mut i = 0;
        while let Some(&a) = args.get(i).filter(|a| a.len() > 1 && a.starts_with('-')) {
            if a == "-m" && interpreter == "python3" {
                self.add(args.get(i + 1).map(|m| format!("{interpreter} -m {m}")));
                return;
            }
            if matches!(a, "-e" | "-p" | "--eval") || (interpreter == "python3" && command_flag(a)) {
                let Some(code) = args.get(i + 1) else { self.unread = true; return };
                match literal_subprocess(code) {
                    Some(words) => self.command(&words.iter().map(String::as_str).collect::<Vec<_>>(), &[], depth),
                    // The program itself is the name: the same code under another prefix, commit or path is the same work.
                    None => self.add(Some(format!("{interpreter} -c {}", &sha256_hex(masked_word(code).as_bytes())[..8]))),
                }
                return;
            }
            i += if matches!(a, "-W" | "-X" | "--import" | "-r" | "--require") { 2 } else { 1 };
        }
        self.add(args.get(i).filter(|a| **a != "-").and_then(|file| file_name(file)));
    }
}

/// A name of at most WHOLE_MAX characters: past them the rest stands as the whole's hash.
pub(crate) fn cut_name(line: &str) -> String {
    match line.char_indices().nth(WHOLE_MAX) {
        Some((cut, _)) => format!("{}\u{2026}{}", &line[..cut], &sha256_hex(line.as_bytes())[..8]),
        None => line.to_owned(),
    }
}

/// One word of a `-c` script with the operands it names: `$@` and `${@:N}` are all of them or those from the Nth on.
fn with_operands(word: String, operands: &[&str]) -> Vec<String> {
    if operands.is_empty() || !word.contains('$') { return vec![word]; }
    let from = match word.as_str() { "$@" | "$*" => Some(1), w => w.strip_prefix("${@:").and_then(|w| w.strip_suffix('}')).and_then(|n| n.parse::<usize>().ok()) };
    if let Some(from) = from { return operands.get(from.max(1) - 1..).unwrap_or_default().iter().map(|w| (*w).to_owned()).collect(); }
    vec![(1..=9).fold(word, |w, n| match operands.get(n - 1) { Some(value) => w.replace(&format!("${{{n}}}"), value).replace(&format!("${n}"), value), None => w })]
}

/// `word` with each command substitution that holds no quote or backslash as one word no program has, the innermost first:
/// read whole, the words around a nested one look like programs of their own (`/pids.max` of `$(cat /x$(cut ..)/pids.max)`).
/// What a substitution runs is read on its own (compile_no_rust); one with quotes stays, where its end is not sure.
fn without_substitutions(word: &str) -> String {
    let mut out = word.to_owned();
    while let Some(at) = out.rfind("$(") {
        let Some(inner) = substitution(&out[at + 2..]).filter(|s| !s.contains(['\'', '"', '\\'])) else { break };
        out.replace_range(at..at + inner.len() + 3, "_sub_");
    }
    out
}

/// The text of a command substitution from past its `$(` to the bracket that closes it; None when none does.
fn substitution(rest: &str) -> Option<&str> {
    let mut depth = 1;
    rest.char_indices().find(|(_, c)| { depth += match c { '(' => 1, ')' => -1, _ => 0 }; depth == 0 }).map(|(end, _)| &rest[..end])
}

pub fn family(argv: &[String]) -> Option<String> {
    let (programs, first) = (Programs::of(argv), family_of(argv));
    let word = |n: &str| n.split(' ').next().unwrap_or_default().to_owned();
    // Of a line that runs more than git, git names nothing (Programs::of), and neither does a builtin.
    let nameless = first.as_deref().map(word).is_none_or(|w| !is_program(&w) || NAMELESS.split_whitespace().chain(RUNNERS).chain(NO_COMMAND).any(|n| n == w) || (w == "git" && programs.names.iter().any(|n| word(n) != "git")));
    if programs.names.len() > 1 || nameless { programs.whole().or(first) } else { first }
}

pub fn derived_family(family: &str, argv: &[String]) -> bool {
    family_of(argv).as_deref() == Some(family) || self::family(argv).as_deref() == Some(family)
}

/// `words` past every shell keyword, assignment and wrapper before the program it runs; None when it runs none.
fn unwrapped<'a>(words: &'a [&'a str]) -> Option<(&'a str, &'a [&'a str])> {
    let mut rest = words;
    loop {
        let (&word, tail) = rest.split_first()?;
        rest = tail;
        if is_assign(word) || OPENS.contains(&word) { continue; }
        let name = basename(word);
        let env = name == "env";
        if !env && !RUNNERS.contains(&name) { return Some((word, tail)); }
        if name == "command" && tail.first().is_some_and(|a| matches!(*a, "-v" | "-V")) { return None; }
        while let Some(&option) = rest.first().filter(|a| a.starts_with('-')) {
            let operand = match name {
                "env" => matches!(option, "-u" | "-C" | "--unset" | "--chdir"),
                "timeout" => matches!(option, "-k" | "-s" | "--kill-after" | "--signal"),
                "nice" => option == "-n",
                "ionice" => matches!(option, "-c" | "-n"),
                "xargs" => matches!(option, "-n" | "-P" | "-I" | "-L" | "-d" | "-a" | "-s"),
                "stdbuf" => matches!(option, "-i" | "-o" | "-e"),
                "exec" => option == "-a",
                _ => false,
            };
            rest = rest.get(if operand { 2.. } else { 1.. }).unwrap_or_default();
        }
        if matches!(name, "timeout" | "taskset" | "chrt") { rest = rest.get(1..).unwrap_or_default(); }
    }
}

pub fn is_interpreter(name: &str) -> bool { interpreter(name).is_some() }

fn interpreter(name: &str) -> Option<&'static str> {
    if name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') == "python" { return Some("python3"); }
    ["node", "ruby"].into_iter().find(|i| *i == name)
}

fn in_bin(path: &str) -> bool { path.rsplit('/').nth(1).is_some_and(|dir| matches!(dir, "bin" | "sbin")) && path.starts_with('/') }

/// A script or program file by its name and the directory it sits in (`scripts/land-gate`), so one file is one name from
/// any checkout; None when its own name is no literal.
fn file_name(path: &str) -> Option<String> {
    let mut parts = path.rsplit('/').filter(|p| !matches!(*p, "" | "." | ".."));
    let file = parts.next().filter(|f| is_program(f))?;
    Some(match parts.next().filter(|dir| is_program(dir) && !path.starts_with("/tmp/")) { Some(dir) => format!("{dir}/{file}"), None => file.to_owned() })
}

/// cargo's options before its verb that take a value.
const CARGO_VALUES: &[&str] = &["--manifest-path", "--config", "--color", "-Z", "-C", "--target-dir"];

/// Where a program's verb stands: past its options, `values` naming those that take one.
fn verb_at(args: &[&str], values: &[&str]) -> usize {
    let mut i = 0;
    while let Some(a) = args.get(i).filter(|a| a.starts_with(['-', '+'])) { i += if values.contains(a) { 2 } else { 1 }; }
    i.min(args.len())
}

/// A program with its subcommand: one word for the tools whose next words are filters or paths, else up to three.
fn program_name(name: &str, args: &[&str]) -> String {
    let values: &[&str] = match name {
        "cargo" => CARGO_VALUES,
        "go" => &["-C"],
        "rustc" => return name.to_owned(),
        "git" => &["-C", "-c", "--git-dir", "--work-tree"],
        _ => {
            let words = args.iter().take(FAMILY_WORDS).copied().take_while(|t| is_subword(t));
            return std::iter::once(name).chain(words).collect::<Vec<_>>().join(" ");
        }
    };
    args.get(verb_at(args, values)).filter(|a| is_subword(a)).map_or_else(|| name.to_owned(), |verb| format!("{name} {verb}"))
}

/// The script with each heredoc's body dropped: it is data, whatever its lines read like. A `<<` with no closing line
/// (a shift in an arithmetic expression) drops nothing.
fn without_heredocs(script: &str) -> String {
    let lines: Vec<&str> = script.split('\n').collect();
    let (mut out, mut i) = (Vec::with_capacity(lines.len()), 0);
    while i < lines.len() {
        out.push(lines[i]);
        if let Some(end) = heredoc_word(lines[i]).and_then(|word| lines[i + 1..].iter().position(|l| l.trim() == word)) { i += end + 1; }
        i += 1;
    }
    out.join("\n")
}

fn heredoc_word(line: &str) -> Option<&str> {
    let (before, after) = line.split_once("<<")?;
    if before.ends_with('<') || after.starts_with('<') { return None; }
    let word = after.trim_start_matches('-').trim_start().trim_start_matches(['\'', '"', '\\']);
    let end = word.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(word.len());
    (end > 0).then(|| &word[..end])
}

/// The functions a script defines (`name() {`): their bodies are read where they stand, so a call names nothing.
fn functions_of(script: &str) -> Vec<&str> {
    script.match_indices("()").filter_map(|(at, _)| script[..at].trim_end_matches([' ', '\t']).rsplit(|c: char| c.is_whitespace() || ";&|{}".contains(c)).next())
        .filter(|name| is_program(name)).collect()
}

/// One direct subprocess call with a flat, literal argv. The general shell spawn reader also
/// reads scalar strings as shell text, which would turn `run("cargo test")` into a false hit.
fn literal_subprocess(script: &str) -> Option<Vec<String>> {
    let (imports, call) = script.trim().strip_prefix("import ")?.split_once([';', '\n'])?;
    let modules: Vec<_> = imports.split(',').map(str::trim).collect();
    if !modules.contains(&"subprocess") || !modules.iter().all(|m| matches!(*m, "subprocess" | "sys")) { return None; }
    let call = call.trim().trim_end_matches(';').trim_end();
    let call = match call.strip_prefix("sys.exit(") {
        Some(inner) if modules.contains(&"sys") => inner.strip_suffix(')')?.trim(),
        _ => call,
    };
    let (method, args) = call.strip_prefix("subprocess.")?.strip_suffix(')')?.split_once('(')?;
    let (list, rest) = args.trim().strip_prefix('[')?.split_once(']')?;
    match (method.trim_end(), rest.trim()) {
        ("run" | "call" | "check_call" | "check_output" | "Popen", "") => (),
        ("run", ", check=True" | ",check=True") => (),
        _ => return None,
    }
    list.trim().strip_suffix(',').unwrap_or(list).split(',').map(|word| {
        let word = word.trim();
        let quote = word.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let value = word.strip_prefix(quote)?.strip_suffix(quote)?;
        (!value.is_empty() && !value.contains([quote, '\\']) && !value.contains(py_space)).then(|| value.to_owned())
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_here_finds_tools_a_login_installed_after_fabd_started() {
        let path = with_home_bins("/h/.local/bin:/usr/bin".into(), Some("/h".into()));
        assert_eq!(path, "/h/.local/bin:/usr/bin:/h/.elan/bin:/h/.cargo/bin");
        assert_eq!(with_home_bins("/usr/bin".into(), None), "/usr/bin");
    }

    fn of(argv: &[&str]) -> Programs { Programs::of(&argv.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()) }

    #[test]
    fn a_wrapper_is_read_through_to_what_it_runs() {
        for (argv, want) in [
            (vec!["cargo", "test", "--locked"], "cargo test"),
            (vec!["cargo", "+nightly", "--config", "a=1", "test", "some_filter"], "cargo test"),
            (vec!["timeout", "-k", "5", "300", "env", "-u", "A", "B=1", "nice", "-n", "5", "cargo", "clippy"], "cargo clippy"),
            (vec!["bash", "-euo", "pipefail", "-c", "cd rust && cargo build --release"], "cargo build"),
            (vec!["bash", "-c", "timeout \"$2\" cargo clippy -p \"$1\" -- \"${@:3}\"", "lint", "one", "600", "-D"], "cargo clippy"),
            (vec!["sh", "-c", "cd \"$1\" && shift && exec \"$@\"", "_", "rust", "cargo", "check"], "cargo check"),
            (vec!["/bin/bash", "-lc", "echo 'start; cargo test'; cd src && env FOO=1 go test ./..."], "go test"),
            (vec!["sh", "-c", "echo start\nexec /usr/bin/rustc main.rs"], "rustc"),
            (vec!["bash", "/home/x/lane-1/scripts/land-gate", "--base", "x"], "scripts/land-gate"),
            (vec!["sh", "-c", "\"$DIR/tools/shim\" --run"], "tools/shim"),
            (vec!["python3.14", "-I", "-m", "pytest", "a.py"], "python3 -m pytest"),
            (vec!["python3", "tools/build.py", "--fast"], "tools/build.py"),
            (vec!["python3", "-I", "-c", r#"import subprocess; subprocess.call(["cargo","test","--locked"])"#], "cargo test"),
            (vec!["python", "-c", "import subprocess\nsubprocess.run(['npm', 'run', 'build'], check=True)"], "npm run build"),
            (vec!["sh", "-c", "for f in a b; do if ! command -v jq; then exit 1; fi; run() { cargo test \"$1\"; }; run $f; done"], "cargo test"),
            (vec!["sh", "-c", "git status\npython3 - <<'EOF'\ncargo build\nEOF\ncargo test"], "cargo test"),
        ] {
            assert_eq!(of(&argv).names, [want], "{argv:?}");
        }
        // Only git itself stands aside: a scanner whose name starts so is work, and its memory is the job's.
        assert_eq!(of(&["sh", "-c", "git fetch; gitleaks detect; cargo fmt"]).names, ["gitleaks detect", "cargo fmt"]);
    }

    #[test]
    fn a_builtin_a_wrapper_or_an_interpreter_alone_names_nothing() {
        for argv in [vec!["sh", "-c", "set -u\necho cargo test; sleep 5 | tail -3; sed -n 1p x"], vec!["timeout", "5", "sleep", "9"], vec!["env"], vec!["bash", "-n", "scripts/land-gate"], vec![]] {
            assert_eq!(of(&argv), Programs::default(), "{argv:?}");
        }
        for argv in [vec!["sh", "-c", "echo 'open"], vec!["bash"], vec!["sh", "-c", "$TOOL run"], vec!["python3", "-"], vec!["sh", "-c", "eval \"$X\""]] {
            assert_eq!(of(&argv), Programs { unread: true, ..Programs::default() }, "{argv:?}");
        }
    }

    #[test]
    fn a_run_is_filed_under_its_script_then_its_tests_never_its_format_check() {
        let all = of(&["sh", "-c", "cargo fmt --check && cargo clippy && cargo test && git diff"]);
        assert_eq!((all.names.len(), all.primary()), (3, Some("cargo test")));
        assert_eq!(of(&["sh", "-c", "cargo clippy; bash scripts/land-gate"]).primary(), Some("scripts/land-gate"));
        let inline = |base: &str| of(&["bash", "-lc", &format!("BASE={base} python3 -c 'import os; os.nice(1)'")]);
        assert_eq!(inline("a"), inline("b"));
        assert!(inline("a").primary().is_some_and(|n| n.starts_with("python3 -c ")));
    }
}
