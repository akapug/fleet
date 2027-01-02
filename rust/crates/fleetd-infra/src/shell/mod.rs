//! Parses shell commands into simple commands (past keywords, assignments, and wrappers),
//! tracks `cd` chains (`cwd`, `cwds`, `cwd_unsettled`; [`folders`] the folders each command may run in), resolves `~` and bound literals,
//! handles nested `$(...)`, backticks, `bash -c`, `ssh`, and here-documents, and enforces
//! configurable byte-budget and recursion-depth caps.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};

mod folders;
mod model;
pub mod py_spawns;

pub use model::{
    basename, is_py_space, normpath, py_isdigit, script_operand, Assigns, Command, LoopBody,
    OverCap, Read, ShellReadConfig, Word, DATA_LITERAL_BYTES_DEFAULT, SHELLS,
};
use folders::{Dirs, Folders, Kind};
use model::{
    after, ansi_c, any_expansion_at, ascii_name, ascii_name_start, assign_match, env_split,
    join, looks_up, one_of, quoted_splits, shell_reads_stdin, shell_valued_count, slice,
    ssh_command, ssh_host, ssh_local_commands, starts, wrapper, wrapper_short_opt,
    wrapper_takes_next, Wrapper, INTERPRETERS, KEYWORDS,
};

/// Python's `shlex.quote`: one shell word. `\w@%+=:,./-` stays bare, anything else and the empty word go in single quotes.
pub fn quote(word: &str) -> String {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\"'\"'"))
}

fn chars_exact(text: &str) -> Vec<char> {
    if text.is_ascii() {
        let mut out = Vec::with_capacity(text.len());
        out.extend(text.bytes().map(char::from));
        out
    } else {
        let mut out = Vec::with_capacity(text.chars().count());
        out.extend(text.chars());
        out
    }
}

fn find_char(s: &[char], ch: char, from: usize) -> Option<usize> {
    s.get(from..)?.iter().position(|&c| c == ch).map(|off| from + off)
}

fn push_slice(out: &mut String, s: &[char], start: usize, end: usize) {
    let part = &s[start.min(s.len())..end.min(s.len())];
    out.reserve(part.len());
    out.extend(part.iter().copied());
}

fn chars_eq_str(chars: &[char], target: &str) -> bool {
    let mut it = target.chars();
    for &c in chars {
        if it.next() != Some(c) {
            return false;
        }
    }
    it.next().is_none()
}

enum Stop {
    /// A reading that ran to the end of its text with something still open: the reason, the 1-based line, and the 1-based
    /// column of the open sign, both counted in the text this reader reads (a nested reader's `base_line` keeps its line
    /// in the whole command).
    Unfinished(&'static str, usize, usize),
    Recursion,
    Cap,
}

const WORD_FLOOR: usize =
    r#"{"dynamic":true,"glob":true,"literal_prefix":"","split":true,"text":""}"#.len();
const COMMAND_FLOOR: usize =
    r#"{"args":[],"assigns":{},"cwd":"","cwd_unsettled":true,"cwds":[],"host":"","origin":"top","piped_from":0,"program":"","redirects":[],"stdin_body":null,"words":[],"wrapped":[]}"#.len();

fn word_floor(w: &Word) -> usize {
    WORD_FLOOR + w.text.len() + w.literal_prefix.as_ref().map_or(0, String::len)
}

type Step<T> = Result<T, Stop>;
/// A here-document of the simple command being read: its delimiter, whether `<<-` strips tabs, whether its body is
/// literal (a quoted delimiter), and whether it is what the command's standard input holds once every redirection is
/// done.
type Doc = (String, bool, bool, bool);

/// What a file descriptor of the simple command being read holds, after its redirections so far in bash's order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Src {
    /// The command's `k`th here-document (its body is read once the line ends).
    Doc(usize),
    /// The command's `k`th here-string.
    Here(usize),
    /// What descriptor `n` held when the command started.
    Inherited(u64),
    /// A process substitution (`< <(cmd)`): cmd's output, whose text this reader does not know.
    Subst,
    /// A file, a closed descriptor, or anything else whose text this reader does not know.
    Other,
}

/// The descriptor a redirection names: a number (`3<<EOF`, `10<file`) or a `{var}` that bash fills with a fresh
/// descriptor of 10 or more, never 0.
#[derive(Clone, Copy)]
enum Fd {
    Num(u64),
    Var,
}

/// The quoting a `${...}` or `` `...` `` body is scanned in. Unquoted, `'...'` and `$'...'` quote. Inside double
/// quotes or an unquoted heredoc, a `'` in `${...}` is literal for some operators (`"${x:-'$(cmd)'}"` runs cmd) and
/// quotes for others (`"${x#'$(cmd)'}"` does not). Backticks inside double quotes also unescape `\"`; unquoted
/// heredoc backticks do not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Bare,
    Dq,
    Heredoc,
}

/// Whether a raw heredoc delimiter quotes any character (`'`, `"`, or `\` not followed by `\n`).
/// A `\<newline>` pair is a POSIX line continuation removed before tokenization, never a quote.
fn delim_quoted(raw: &[char]) -> bool {
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            '\'' | '"' => return true,
            '\\' => {
                if raw.get(i + 1) == Some(&'\n') {
                    i += 2;
                } else {
                    return true;
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// Unescape a `` `...` `` command substitution body as POSIX/bash does before parsing it:
/// `\` removes itself before `$`, `` ` ``, `\` (and `"` when inside double quotes), and `\<newline>` is dropped.
fn unescape_backtick(chars: &[char], in_dq: bool) -> Vec<char> {
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            if let Some(&next) = chars.get(i + 1) {
                if next == '\n' {
                    i += 2;
                    continue;
                }
                if matches!(next, '$' | '`' | '\\') || (in_dq && next == '"') {
                    out.push(next);
                    i += 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn group_prefix(word: &Word) -> bool {
    !word.dynamic
        && matches!(
            word.text.as_str(),
            "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" | "{"
        )
}

fn loop_prefix(word: &Word) -> bool {
    group_prefix(word) || (!word.dynamic && matches!(word.text.as_str(), "time" | "coproc"))
}

fn is_small_xargs_batch(raw: Option<&str>) -> bool {
    raw.and_then(|s| s.parse::<u32>().ok()).is_some_and(|n| (1..=4).contains(&n))
}

/// Whether one `xargs` option word (and the word after it) makes xargs start its command once per item or tiny batch:
/// -I/-i/--replace, or a -n/-L/--max-args/--max-lines count of 1..=4 (-l alone is -L 1). A plain xargs packs many items a run.
fn xargs_each(t: &str, next: Option<&str>) -> bool {
    if let Some(long) = t.strip_prefix("--") {
        let (name, value) = long.split_once('=').map_or((long, None), |(n, v)| (n, Some(v)));
        return name == "replace"
            || (matches!(name, "max-args" | "max-lines") && is_small_xargs_batch(value.or(next)));
    }
    let flags: Vec<char> = t.chars().skip(1).collect();
    for (k, flag) in flags.iter().enumerate() {
        let rest: String = flags[k + 1..].iter().collect();
        match flag {
            'I' | 'i' => return true,
            'n' | 'L' => return is_small_xargs_batch(if rest.is_empty() { next } else { Some(rest.as_str()) }),
            'l' => return rest.is_empty() || is_small_xargs_batch(Some(rest.as_str())),
            'P' | 'd' | 'a' | 's' | 'E' | 'e' => return false,
            _ => {}
        }
    }
    false
}

fn set_once(slot: &mut Option<String>, why: &str) {
    if slot.is_none() {
        *slot = Some(why.to_string());
    }
}

/// A loop whose `done` the reader has not met yet (`Reader::loop_word`).
struct LoopFrame {
    kind: &'static str,
    items: Option<Vec<Word>>,
    first: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
    Keywords,
    Assigns,
    Plain,
    Other,
}

struct Reader<'o, 'e> {
    s: Vec<char>,
    i: usize,
    n: usize,
    out: &'o mut Read,
    environ: &'e BTreeMap<String, String>,
    origin: &'static str,
    host: Option<String>,
    depth: usize,
    cwd: Option<String>,
    max_depth: usize,
    max_paren_frames: usize,
    pending_docs: Vec<(Option<usize>, Doc)>,
    cwd_chain: bool,
    cwd_after_chain: bool,
    docs_for_last: Vec<Doc>,
    pipe_from: Option<usize>,
    piped: bool,
    braces: bool,
    frames: usize,
    head: Head,
    pending: usize,
    folders: Folders,
    local_routes: bool,
    /// The here-strings (`<<< word`) of the simple command being read, in order.
    heres: Vec<Word>,
    /// What each descriptor the simple command being read redirects holds so far.
    fds: Vec<(u64, Src)>,
    /// The first of `out.commands` this reader read: a group's here-document reaches the commands from here on.
    first: usize,
    /// The descriptors an `exec` without a command pointed at a body or a substitution (`exec 3< <(cmd)`): they hold
    /// for every later command this reader reads.
    exec_fed: Vec<u64>,
    /// The loops this reader opened and has not closed, innermost last.
    loop_frames: Vec<LoopFrame>,
    /// The simple command being read runs under an `xargs` that starts it once per input item (`xargs_each`).
    each_item: bool,
    /// 1-based line number in the outer command where `self.s` starts.
    base_line: usize,
    /// Variables assigned by `mktemp -d` with a literal template in this shell scope: var name -> resolved template path.
    mktemp_dirs: BTreeMap<String, String>,
    /// Saved `mktemp_dirs` scopes across subshells `( ... )`.
    mktemp_stack: Vec<BTreeMap<String, String>>,
    /// Variable names dynamically assigned in this script (so `mktemp -d` does not fall back to stale `environ["TMPDIR"]`).
    dynamic_vars: HashSet<String>,
}

impl<'o, 'e> Reader<'o, 'e> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        text: Vec<char>,
        out: &'o mut Read,
        environ: &'e BTreeMap<String, String>,
        origin: &'static str,
        depth: usize,
        cwd: Option<String>,
        max_depth: usize,
        max_paren_frames: usize,
        host: Option<String>,
    ) -> Self {
        let n = text.len();
        let names = |name: &str| text.windows(name.len()).any(|w| chars_eq_str(w, name));
        out.cd_searches |= names("CDPATH") || names("cdable_vars");
        let folders = Folders::new(Dirs::of(vec![cwd.clone()]));
        let first = out.commands.len();
        Self {
            s: text,
            i: 0,
            n,
            out,
            environ,
            origin,
            host,
            depth,
            cwd,
            max_depth,
            max_paren_frames,
            pending_docs: Vec::new(),
            cwd_chain: false,
            cwd_after_chain: false,
            docs_for_last: Vec::new(),
            pipe_from: None,
            piped: false,
            braces: false,
            frames: 0,
            head: Head::Keywords,
            pending: 0,
            folders,
            local_routes: false,
            heres: Vec::new(),
            fds: Vec::new(),
            first,
            exec_fed: Vec::new(),
            loop_frames: Vec::new(),
            each_item: false,
            base_line: 1,
            mktemp_dirs: BTreeMap::new(),
            mktemp_stack: Vec::new(),
            dynamic_vars: HashSet::new(),
        }
    }

    fn line_at(&self, pos: usize) -> usize {
        self.base_line + self.s[..pos.min(self.n)].iter().filter(|&&c| c == '\n').count()
    }

    /// The 1-based column of `pos` on the line it falls on: characters since the line's own newline, in this text's
    /// reading (a nested reader counts inside its body, whose `base_line` still says the line in the whole command).
    fn col_at(&self, pos: usize) -> usize {
        let pos = pos.min(self.n);
        let last = self.s[..pos].iter().rposition(|&c| c == '\n').map_or(0, |nl| nl + 1);
        pos - last + 1
    }

    fn mark_unread(&mut self, why: &str, pos: usize) {
        if self.out.unread.is_none() {
            self.out.unread = Some(why.to_string());
            self.out.unread_line = Some(self.line_at(pos));
            self.out.unread_col = Some(self.col_at(pos));
        }
    }

    /// A loop keyword in command position opens, starts or closes a loop's per-iteration range (`Read.loop_bodies`):
    /// a `while`/`until` runs from its keyword (the condition is read every time round), a `for` from its `do`; `done`
    /// closes the innermost. A `for`'s list is set where its head is read (`command`).
    fn loop_word(&mut self, word: &Word) {
        if word.dynamic {
            return;
        }
        let at = self.out.commands.len();
        match word.text.as_str() {
            "while" => self.loop_frames.push(LoopFrame { kind: "while", items: None, first: Some(at) }),
            "until" => self.loop_frames.push(LoopFrame { kind: "until", items: None, first: Some(at) }),
            "for" => self.loop_frames.push(LoopFrame { kind: "for", items: None, first: None }),
            "do" => {
                if let Some(frame) = self.loop_frames.last_mut() {
                    frame.first.get_or_insert(at);
                }
            }
            "done" => {
                if let Some(LoopFrame { kind, items, first: Some(first) }) = self.loop_frames.pop() {
                    self.out.loop_bodies.push(LoopBody { kind, items, first, end: at });
                }
            }
            _ => {}
        }
    }

    /// Something here may move the shell in a way this reader does not follow: no command's folder is known.
    fn unseen(&mut self) {
        self.out.moved_unseen = true;
        self.out.cwd_unsettled = true;
    }

    fn chain_ended(&mut self) {
        self.cwd_chain = false;
        self.cwd_after_chain = true;
    }

    /// A reserved word in command position, as the folders read it.
    fn folder_word(&mut self, word: &str) {
        let at = self.out.commands.len();
        if let Some(first) = self.folders.word(word, at) {
            if self.out.commands[first..].iter().any(|c| c.program() == "cd") {
                for command in &mut self.out.commands[first..] {
                    command.cwds = Some(vec![None]);
                    command.cwd_reached.clear();
                }
            }
        }
    }

    /// Where the command being read runs: every folder it may, and the one it does when each cd before it ran
    /// ([`Command::cwd_reached`]).
    fn place(&self, command: &mut Command) {
        command.cwd_unsettled = self.cwd_after_chain;
        command.cwds = Some(self.folders.here.may.to_vec());
        command.cwd_unknown_cd = self.folders.here.unknown_cd.clone();
        command.cwd_unknown_may_stay = self.folders.here.unknown_may_stay;
        if let (Some(dir), Some(tried)) = (self.folders.reached(), &self.out.cds) {
            command.cwd_reached.push(dir.to_string());
            command.cwd_reached.extend(tried.iter().filter(|t| *t != dir).cloned());
            if command.cwd_reached.iter().any(|d| self.out.cd_needs.contains_key(d)) {
                let mut need = Vec::new();
                for d in &command.cwd_reached {
                    let check = self.out.cd_needs.get(d).unwrap_or(d);
                    if !need.contains(check) {
                        need.push(check.clone());
                    }
                }
                command.cwd_need = need;
            }
        }
    }

    fn cd(
        &mut self,
        target: Option<String>,
        unknown_label: Option<&str>,
        sure: bool,
        probe: Option<&str>,
    ) {
        for dir in self.folders.cd(target.as_deref(), unknown_label, sure, self.out.dirs_on_disk, probe) {
            // `cds` is None once a target cannot be said, or past the folders worth checking.
            match (&mut self.out.cds, dir) {
                (Some(tried), Some(dir)) if tried.len() < 16 => {
                    if !tried.contains(&dir) {
                        tried.push(dir);
                    }
                }
                (cds, _) => *cds = None,
            }
        }
    }

    /// Resolve a `mktemp -d` command substitution assigned to a variable (`d=$(mktemp -d ...)`).
    /// Returns the normalized template path (e.g. `/tmp/pnc.XXXXXX` or `/tmp/tmp.XXXXXXXXXX`) when the substitution is a
    /// single local `mktemp -d` call with a literal template (or default `$TMPDIR`/`/tmp`), no `-u`/`--dry-run`, no dynamic
    /// or glob arguments, and no stdout redirect.
    fn mktemp_dir_from_assign(&self, value_text: &str, subst_cmd: Option<usize>) -> Option<String> {
        if self.folders.in_conditional() {
            return None;
        }
        let cmd_idx = subst_cmd?;
        let inner = if value_text.starts_with("$(") && value_text.ends_with(')') {
            &value_text[2..value_text.len() - 1]
        } else if value_text.starts_with('`') && value_text.ends_with('`') && value_text.len() >= 2 {
            &value_text[1..value_text.len() - 1]
        } else {
            return None;
        };
        if inner.chars().any(|c| matches!(c, ';' | '&' | '|' | '\n')) {
            return None;
        }
        let cmd = self.out.commands.get(cmd_idx)?;
        if cmd.origin != "subst"
            || cmd.program() != "mktemp"
            || cmd.stdout_redirected
            || !cmd.wrapped.iter().all(|w| matches!(w.as_str(), "command" | "builtin"))
        {
            return None;
        }
        let args = cmd.args();
        let (mut has_d, mut dry_run, mut use_tmpdir, mut after_dd) = (false, false, false, false);
        let mut explicit_tmpdir: Option<String> = None;
        let mut suffix = String::new();
        let mut template: Option<String> = None;
        let mut k = 0;
        while k < args.len() {
            let w = &args[k];
            if w.dynamic || w.glob {
                return None;
            }
            let t = w.text.as_str();
            if !after_dd && t == "--" {
                after_dd = true;
                k += 1;
                continue;
            }
            if !after_dd && t.starts_with('-') && t.len() > 1 {
                if t == "--directory" {
                    has_d = true;
                } else if t == "--dry-run" {
                    dry_run = true;
                } else if t == "--quiet" {
                    // allowed
                } else if t == "--tmpdir" {
                    use_tmpdir = true;
                } else if let Some(dir) = t.strip_prefix("--tmpdir=") {
                    if dir.is_empty() {
                        use_tmpdir = true;
                    } else {
                        explicit_tmpdir = Some(dir.to_string());
                    }
                } else if let Some(suf) = t.strip_prefix("--suffix=") {
                    suffix = suf.to_string();
                } else if t == "--suffix" {
                    k += 1;
                    let next = args.get(k)?;
                    if next.dynamic || next.glob {
                        return None;
                    }
                    suffix = next.text.clone();
                } else if t.starts_with("--") {
                    return None;
                } else {
                    let chars: Vec<char> = t[1..].chars().collect();
                    let mut idx = 0;
                    while idx < chars.len() {
                        match chars[idx] {
                            'd' => has_d = true,
                            'u' => dry_run = true,
                            'q' => {}
                            't' => use_tmpdir = true,
                            'p' => {
                                let rest: String = chars[idx + 1..].iter().collect();
                                if !rest.is_empty() {
                                    explicit_tmpdir = Some(rest);
                                } else {
                                    k += 1;
                                    let next = args.get(k)?;
                                    if next.dynamic || next.glob {
                                        return None;
                                    }
                                    explicit_tmpdir = Some(next.text.clone());
                                }
                                break;
                            }
                            _ => return None,
                        }
                        idx += 1;
                    }
                }
                k += 1;
                continue;
            }
            if template.is_some() {
                return None;
            }
            template = Some(t.to_string());
            k += 1;
        }
        if !has_d || dry_run {
            return None;
        }
        let resolve_tmpdir = || -> Option<String> {
            if let Some(w) = cmd.assigns.get("TMPDIR") {
                if w.dynamic || w.glob {
                    return None;
                }
                if !w.text.is_empty() {
                    return Some(w.text.clone());
                }
            }
            if let Some(v) = self.out.bound.get("TMPDIR") {
                if !v.is_empty() {
                    return Some(v.clone());
                }
            }
            if self.dynamic_vars.contains("TMPDIR") {
                return None;
            }
            if let Some(v) = self.environ.get("TMPDIR") {
                if !v.is_empty() {
                    return Some(v.clone());
                }
            }
            Some("/tmp".to_string())
        };
        let raw = if let Some(dir) = explicit_tmpdir {
            if template.as_deref().is_some_and(|t| t.starts_with('/')) {
                return None;
            }
            format!("{}{suffix}", join(&dir, template.as_deref().unwrap_or("tmp.XXXXXXXXXX")))
        } else if use_tmpdir {
            if template.as_deref().is_some_and(|t| t.contains('/')) {
                return None;
            }
            let dir = resolve_tmpdir()?;
            format!("{}{suffix}", join(&dir, template.as_deref().unwrap_or("tmp.XXXXXXXXXX")))
        } else if let Some(t) = template {
            format!("{t}{suffix}")
        } else {
            let dir = resolve_tmpdir()?;
            format!("{}{suffix}", join(&dir, "tmp.XXXXXXXXXX"))
        };
        if raw.starts_with('/') {
            Some(normpath(&raw))
        } else if let [Some(cur)] = self.folders.here.may.as_slice() {
            Some(normpath(&join(if cur.is_empty() { "/" } else { cur }, &raw)))
        } else {
            None
        }
    }

    /// Variable `name` gets a value here (`Read.made_vars`). In a branch, a loop, a pipeline, the background or a subshell, or a
    /// second time, nobody can say what it holds later; `mktemp` wants three X, and only a parent the words name counts.
    fn var_set(&mut self, name: &str, value: &str) {
        let mut next = (self.i..self.n).map(|k| self.s[k]).skip_while(|c| matches!(c, ' ' | '\t'));
        let own = match (next.next(), next.next()) {
            (Some('|'), after) => after == Some('|'),
            (Some('&'), after) => after == Some('&'),
            _ => true,
        };
        let sure = own && self.folders.settled_so_far() && self.mktemp_dirs.get(name).is_some_and(|dir| {
            basename(dir).contains("XXX") && value.contains(&parent_dir(dir))
        });
        self.out.made_vars.entry(name.to_string()).and_modify(|once| *once = false).or_insert(sure);
    }

    /// Resolve a dynamic `cd` operand (`$d`, `${d}`, `$d/..`, `${d}/sub`) when `d` came from `mktemp -d`.
    /// Returns `(resolved_path, mktemp_parent_to_stat)` where `mktemp_parent_to_stat` is `Some(parent)` when the resolved
    /// path is the `mktemp -d` directory itself (created at runtime iff `parent` exists on disk); last, that parent in any case.
    fn resolve_mktemp_cd(&self, w: &Word) -> Option<(String, Option<String>, String)> {
        if !w.dynamic || w.glob {
            return None;
        }
        let rest = w.text.strip_prefix('$')?;
        let (name, tail) = if let Some(braced) = rest.strip_prefix('{') {
            let end = braced.find('}')?;
            let name = &braced[..end];
            if name.is_empty()
                || !name.chars().next().is_some_and(ascii_name_start)
                || !name.chars().all(ascii_name)
            {
                return None;
            }
            (name, &braced[end + 1..])
        } else {
            let mut end = 0;
            for (idx, ch) in rest.char_indices() {
                if (idx == 0 && ascii_name_start(ch)) || (idx > 0 && ascii_name(ch)) {
                    end = idx + ch.len_utf8();
                } else {
                    break;
                }
            }
            if end == 0 {
                return None;
            }
            (&rest[..end], &rest[end..])
        };
        if !tail.is_empty() && (!tail.starts_with('/') || tail.contains(['$', '`'])) {
            return None;
        }
        let dir = self.mktemp_dirs.get(name)?;
        if tail.is_empty() {
            return Some((dir.clone(), Some(parent_dir(dir)), parent_dir(dir)));
        }
        if self.out.cd_physical && tail.split('/').any(|p| p == "..") {
            return None;
        }
        let resolved = normpath(&join(dir, tail.trim_start_matches('/')));
        let parent = (resolved == *dir).then(|| parent_dir(&resolved));
        Some((resolved, parent, parent_dir(dir)))
    }

    fn at(&self, i: usize) -> Option<char> {
        self.s.get(i).copied()
    }

    /// Skip any `\<newline>` line continuations starting at `i`.
    fn skip_cont(&self, mut i: usize) -> usize {
        while starts(&self.s, i, "\\\n") {
            i += 2;
        }
        i
    }

    fn nested(&mut self, body: Vec<char>, origin: &'static str, host: Option<String>, base_line: usize) -> Step<()> {
        if self.local_routes && origin != "shell-c" {
            return Ok(());
        }
        if self.depth >= self.max_depth {
            self.mark_unread("too deep", self.i);
            return Ok(());
        }
        let origin_of = if self.origin == "remote" {
            "remote"
        } else {
            origin
        };
        let host_of = if origin == "remote" {
            host
        } else {
            self.host.clone()
        };
        let after_chain = self.cwd_after_chain;
        let mut nested = Reader::new(
            body,
            self.out,
            self.environ,
            origin_of,
            self.depth + 1,
            self.cwd.clone(),
            self.max_depth,
            self.max_paren_frames,
            host_of,
        );
        nested.base_line = base_line;
        nested.local_routes = self.local_routes;
        nested.cwd_after_chain = after_chain;
        nested.folders = Folders::new(self.folders.here.clone());
        nested.folders.own = origin == "shell-c";
        nested.frames = self.frames;
        nested.statements()
    }

    fn enter(&mut self) -> Step<()> {
        self.frames += 1;
        if self.frames > self.max_paren_frames {
            return Err(Stop::Recursion);
        }
        Ok(())
    }

    fn matching_paren(&mut self, at: usize) -> Step<usize> {
        self.enter()?;
        let got = self.matching_paren_in(at);
        self.frames -= 1;
        got
    }

    fn matching_paren_in(&mut self, at: usize) -> Step<usize> {
        let open = at.saturating_sub(1);
        let (mut depth, mut i) = (1usize, at);
        while i < self.n {
            let c = self.s[i];
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == '\'' {
                match find_char(&self.s, '\'', i + 1) {
                    Some(j) => i = j + 1,
                    None => return Err(Stop::Unfinished("quote", self.line_at(i), self.col_at(i))),
                }
                continue;
            }
            if c == '"' {
                i = self.dq_region(i + 1, false)?;
                continue;
            }
            if c == '$' && matches!(self.at(self.skip_cont(i + 1)), Some('\'' | '{')) {
                // A fresh unquoted context: `$'\''` and `${x:-')'}` hold no quote or paren of their own.
                i = self.expansion(i, Ctx::Bare, false)?;
                continue;
            }
            if self.local_routes && starts(&self.s, i, "<<") {
                // A delimiter in a heredoc body is not the end of a substitution.
                return Err(Stop::Unfinished("heredoc in substitution", self.line_at(i), self.col_at(i)));
            }
            if c == '(' {
                depth += 1;
            } else if c == ')' {
                depth -= 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            i += 1;
        }
        Err(Stop::Unfinished("substitution", self.line_at(open), self.col_at(open)))
    }

    /// The index just past the `"` that closes a double-quoted region whose text starts at `i`, past the expansions
    /// in it, reading what they run when `read`.
    fn dq_region(&mut self, i: usize, read: bool) -> Step<usize> {
        self.enter()?;
        let got = self.dq_region_in(i, read);
        self.frames -= 1;
        got
    }

    fn dq_region_in(&mut self, mut i: usize, read: bool) -> Step<usize> {
        let open = i.saturating_sub(1);
        while i < self.n {
            match self.s[i] {
                '\\' => i += 2,
                '"' => return Ok(i + 1),
                _ => i = self.expansion(i, Ctx::Dq, read)?,
            }
        }
        Err(Stop::Unfinished("quote", self.line_at(open), self.col_at(open)))
    }

    fn close_backtick(&self, mut i: usize) -> Step<usize> {
        let open = i.saturating_sub(1);
        while i < self.n {
            if self.s[i] == '\\' {
                i += 2;
                continue;
            }
            if self.s[i] == '`' {
                return Ok(i);
            }
            i += 1;
        }
        Err(Stop::Unfinished("backtick", self.line_at(open), self.col_at(open)))
    }

    /// The one bounded scanner for expansions: the expansion or substitution at `k` (`$(...)`, `$((...))`, `${...}`,
    /// a backtick, or `$'...'` in `ctx`), reading what it runs when `read`. Returns the index just past it, or `k + 1`
    /// for any other character.
    fn expansion(&mut self, k: usize, ctx: Ctx, read: bool) -> Step<usize> {
        match self.s[k] {
            '`' => {
                let j = self.close_backtick(k + 1)?;
                if read {
                    let inner = unescape_backtick(&self.s[k + 1..j], ctx == Ctx::Dq);
                    self.nested(inner, "subst", None, self.line_at(k))?;
                }
                Ok(j + 1)
            }
            '$' => {
                let after_dollar = self.skip_cont(k + 1);
                match self.at(after_dollar) {
                    Some('(') => self.dollar_paren_at(k, after_dollar, read),
                    Some('{') => Ok(self.param_end(after_dollar + 1, ctx, read)? + 1),
                    Some('\'') if ctx == Ctx::Bare => ansi_c(&self.s, after_dollar + 1)
                        .map(|(_, end)| end)
                        .ok_or_else(|| Stop::Unfinished("quote", self.line_at(k), self.col_at(k))),
                    Some('\'') => {
                        // Inside double quotes bash's reading of `$'` in an expansion is not pinned down here.
                        self.mark_unread("quote in expansion", k);
                        Ok(k + 1)
                    }
                    _ => Ok(k + 1),
                }
            }
            _ => Ok(k + 1),
        }
    }

    /// `$(...)` or `$((...))` starting at `$` (`k`) whose `(` is at `open`: the index just past its close, reading
    /// what it runs when `read`. As bash does, `$((` is arithmetic only when the paren it opens closes right before
    /// the final one (`$((1+2))`); else (`$((cmd) ; cmd2)`) it is a substitution whose first command is a subshell.
    fn dollar_paren_at(&mut self, k: usize, open: usize, read: bool) -> Step<usize> {
        let end = self.matching_paren(open + 1)?;
        if !read {
            return Ok(end + 1);
        }
        let second = self.skip_cont(open + 1);
        let arith = self.at(second) == Some('(')
            && end > second + 1
            && self.s[end - 1] == ')'
            && self.matching_paren(second + 1).ok() == Some(end - 1);
        if arith {
            self.arith(second + 1, end - 1)?;
        } else {
            let body = self.s[(open + 1).min(end)..end].to_vec();
            self.nested(body, "subst", None, self.line_at(k))?;
        }
        Ok(end + 1)
    }

    /// Read every substitution in the arithmetic text `s[from..to]`, never past `to`. Bash reads a `'` there as
    /// itself and runs the substitution it holds before the expression fails, so a `'` is marked unread.
    fn arith(&mut self, from: usize, to: usize) -> Step<()> {
        let mut k = from;
        while k < to {
            k = match self.s[k] {
                '\'' => {
                    self.mark_unread("quote in arithmetic", k);
                    k + 1
                }
                '\\' => k + 2,
                '"' => self.dq_region(k + 1, true)?,
                _ => self.expansion(k, Ctx::Dq, true)?,
            };
        }
        if k > to {
            return Err(Stop::Unfinished("expansion", self.line_at(from), self.col_at(from)));
        }
        Ok(())
    }

    /// The `}` that closes a `${` whose body starts at `from`, scanned as bash does in `ctx`, reading every
    /// substitution in it when `read`: what the shell will run, the guards see.
    fn param_end(&mut self, from: usize, ctx: Ctx, read: bool) -> Step<usize> {
        self.enter()?;
        let got = self.param_end_in(from, ctx, read);
        self.frames -= 1;
        got
    }

    fn param_end_in(&mut self, from: usize, ctx: Ctx, read: bool) -> Step<usize> {
        let open = from.saturating_sub(2);
        let mut k = from;
        while k < self.n {
            k = match self.s[k] {
                '}' => return Ok(k),
                '\\' => k + 2,
                '\'' if ctx == Ctx::Bare => {
                    find_char(&self.s, '\'', k + 1).ok_or_else(|| Stop::Unfinished("quote", self.line_at(k), self.col_at(k)))? + 1
                }
                '\'' => self.dq_single(k, read)?,
                '"' => self.dq_region(k + 1, read)?,
                _ => self.expansion(k, ctx, read)?,
            };
        }
        Err(Stop::Unfinished("expansion", self.line_at(open), self.col_at(open)))
    }

    /// A `'` at `k` in a double-quoted `${...}` body: bash reads it as itself for some operators and as a quote for
    /// others. Both readings agree when the span to the next `'` holds no `}`, `"` or `\\` and every expansion in
    /// it ends inside it: those expansions are read (they run under the literal reading) and the scan goes on past
    /// the span. Otherwise the reading is marked unread and goes on as the quoting reading does.
    fn dq_single(&mut self, k: usize, read: bool) -> Step<usize> {
        let q = find_char(&self.s, '\'', k + 1).ok_or_else(|| Stop::Unfinished("quote", self.line_at(k), self.col_at(k)))?;
        let mut p = k + 1;
        while p < q {
            if one_of(self.s[p], "}\"\\") {
                self.mark_unread("quote in expansion", p);
                break;
            }
            let next = match self.expansion(p, Ctx::Dq, false) {
                Ok(next) => next,
                // Under the literal reading it never closes: the readings part here.
                Err(Stop::Unfinished(_, _, _)) => q + 1,
                Err(stop) => return Err(stop),
            };
            if next > q {
                self.mark_unread("quote in expansion", p);
                break;
            }
            if read && next > p + 1 {
                self.expansion(p, Ctx::Dq, true)?;
            }
            p = next;
        }
        Ok(q + 1)
    }

    /// The expansion at `$` in a word, in quoting context `ctx`: its text goes to `parts`; true when it is dynamic.
    fn dollar(&mut self, parts: &mut String, ctx: Ctx) -> Step<bool> {
        let i = self.i;
        let after_dollar = self.skip_cont(i + 1);
        let nxt = self.at(after_dollar);
        if nxt == Some('(') {
            let end = self.dollar_paren_at(i, after_dollar, true)?;
            push_slice(parts, &self.s, i, end);
            self.i = end;
            return Ok(true);
        }
        if nxt == Some('{') {
            // `${V:-$(cmd)}` and its kin run what is inside: read it, to the expansion's real close.
            let j = self.param_end(after_dollar + 1, ctx, true)?;
            let name = slice(&self.s, after_dollar + 1, j);
            self.i = j + 1;
            return Ok(self.settle(&name, i, j + 1, parts));
        }
        if nxt.is_some_and(ascii_name_start) {
            let mut end = after_dollar + 1;
            while end < self.n && ascii_name(self.s[end]) {
                end += 1;
            }
            self.i = end;
            let name = slice(&self.s, after_dollar, end);
            return Ok(self.settle(&name, i, end, parts));
        }
        if nxt.is_some_and(|c| one_of(c, "@*#?!$-0123456789")) {
            push_slice(parts, &self.s, i, after_dollar + 1);
            self.i = after_dollar + 1;
            return Ok(true);
        }
        parts.push('$');
        self.i = i + 1;
        Ok(false)
    }

    fn settle(&self, name: &str, start: usize, end: usize, parts: &mut String) -> bool {
        if self.local_routes {
            // The reader's inferred bindings do not model shell scope or
            // conditional execution, so they cannot establish a definite route.
            push_slice(parts, &self.s, start, end);
            return true;
        }
        match self.out.bound.get(name).or_else(|| self.environ.get(name)) {
            Some(value) => {
                parts.push_str(value);
                false
            }
            None => {
                push_slice(parts, &self.s, start, end);
                true
            }
        }
    }

    fn backticked(&mut self, j: usize, in_dq: bool) -> Step<()> {
        let inner = unescape_backtick(&self.s[self.i + 1..j], in_dq);
        self.nested(inner, "subst", None, self.line_at(self.i))
    }

    fn word(&mut self) -> Step<Word> {
        let mut parts = String::new();
        let (mut dynamic, mut glob, mut split, mut subst) = (false, false, false, false);
        let mut literal_prefix: Option<String> = None;
        let start = self.i;
        while self.i < self.n {
            let c = self.s[self.i];
            if one_of(c, "<>") && self.at(self.i + 1) == Some('(') {
                // A process substitution, alone or inside a word (`<(cmd)`, `/<(cmd)`, `2>(cmd)`): cmd runs, and the
                // word is a path to what it prints.
                let j = self.matching_paren(self.i + 2)?;
                let body = self.s[(self.i + 2).min(j)..j].to_vec();
                self.nested(body, "subst", None, self.line_at(self.i))?;
                push_slice(&mut parts, &self.s, self.i, j + 1);
                (dynamic, subst) = (true, true);
                self.i = j + 1;
                continue;
            }
            if one_of(c, " \t\r\n;&|()<>") {
                break;
            }
            if c == '\'' {
                let j = find_char(&self.s, '\'', self.i + 1)
                    .ok_or_else(|| Stop::Unfinished("quote", self.line_at(self.i), self.col_at(self.i)))?;
                push_slice(&mut parts, &self.s, self.i + 1, j);
                self.i = j + 1;
            } else if c == '"' {
                let open = self.i;
                self.i += 1;
                loop {
                    if self.i >= self.n {
                        return Err(Stop::Unfinished("quote", self.line_at(open), self.col_at(open)));
                    }
                    let d = self.s[self.i];
                    if d == '"' {
                        self.i += 1;
                        break;
                    }
                    if d == '\\' && self.at(self.i + 1).is_some_and(|e| one_of(e, "\"\\$`\n")) {
                        let e = self.s[self.i + 1];
                        if e != '\n' {
                            parts.push(e);
                        }
                        self.i += 2;
                    } else if d == '$' {
                        split = quoted_splits(&self.s, self.i) || split;
                        if literal_prefix.is_none() && any_expansion_at(&self.s, self.i) {
                            literal_prefix = Some(parts.clone());
                        }
                        dynamic = self.dollar(&mut parts, Ctx::Dq)? || dynamic;
                    } else if d == '`' {
                        if literal_prefix.is_none() {
                            literal_prefix = Some(parts.clone());
                        }
                        let j = self.close_backtick(self.i + 1)?;
                        self.backticked(j, true)?;
                        push_slice(&mut parts, &self.s, self.i, j + 1);
                        dynamic = true;
                        self.i = j + 1;
                    } else {
                        let run = self.i;
                        self.i += 1;
                        while self.i < self.n && !one_of(self.s[self.i], "\"\\$`") {
                            self.i += 1;
                        }
                        push_slice(&mut parts, &self.s, run, self.i);
                    }
                }
            } else if c == '\\' {
                if let Some(e) = self.at(self.i + 1) {
                    if e != '\n' {
                        parts.push(e);
                    }
                }
                self.i += 2;
            } else if c == '$' && self.at(self.skip_cont(self.i + 1)) == Some('\'') {
                // ANSI-C quoting: `$'git' push` runs git, so the word is its decoded text.
                let open = self.skip_cont(self.i + 1);
                let (text, end) = ansi_c(&self.s, open + 1)
                    .ok_or_else(|| Stop::Unfinished("quote", self.line_at(self.i), self.col_at(self.i)))?;
                parts.push_str(&text);
                self.i = end;
            } else if c == '$' && self.at(self.skip_cont(self.i + 1)) == Some('"') {
                // A locale string (`$"..."`) reads as the double-quoted string it translates.
                self.i = self.skip_cont(self.i + 1);
            } else if c == '$' {
                if any_expansion_at(&self.s, self.i) {
                    if literal_prefix.is_none() {
                        literal_prefix = Some(parts.clone());
                    }
                    split = true;
                }
                dynamic = self.dollar(&mut parts, Ctx::Bare)? || dynamic;
            } else if c == '`' {
                if literal_prefix.is_none() {
                    literal_prefix = Some(parts.clone());
                }
                split = true;
                let j = self.close_backtick(self.i + 1)?;
                self.backticked(j, false)?;
                push_slice(&mut parts, &self.s, self.i, j + 1);
                dynamic = true;
                self.i = j + 1;
            } else {
                if c == '~' && self.i == start {
                    if let Some(home) = self.environ.get("HOME").filter(|h| !h.is_empty()) {
                        if self.at(self.i + 1).is_none_or(|e| one_of(e, "/ \t\n;&|)")) {
                            parts.push_str(home);
                            self.i += 1;
                            continue;
                        }
                    }
                }
                let run = self.i;
                while self.i < self.n {
                    let ch = self.s[self.i];
                    if one_of(ch, " \t\r\n;&|()<>'\"\\$`") {
                        break;
                    }
                    if one_of(ch, "*?[") {
                        glob = true;
                    } else if ch == '{' {
                        for &wch in &self.s[self.i..(self.i + 80).min(self.n)] {
                            if wch == '}' {
                                break;
                            }
                            if wch == ',' {
                                glob = true;
                                break;
                            }
                        }
                    }
                    self.i += 1;
                }
                push_slice(&mut parts, &self.s, run, self.i);
            }
        }
        Ok(Word {
            text: parts,
            dynamic,
            glob,
            literal_prefix,
            split,
            subst,
        })
    }

    fn heredoc_bodies(&mut self) -> Step<()> {
        for (command, (delim, strip, literal, stdin)) in std::mem::take(&mut self.pending_docs) {
            let body_start = self.i;
            let mut at = self.i;
            // Unquoted, bash joins `\<newline>` before it looks for the closing word: the pieces read so far, and where
            // their line starts.
            let mut joined: Vec<char> = Vec::new();
            let mut joined_at = None;
            let body_end = loop {
                let nl = find_char(&self.s, '\n', at);
                let line_end = nl.unwrap_or(self.n);
                let mut line = &self.s[at..line_end];
                let start = joined_at.unwrap_or(at);
                if !literal && line.iter().rev().take_while(|&&c| c == '\\').count() % 2 == 1 {
                    if let Some(nl) = nl {
                        joined.extend_from_slice(&line[..line.len() - 1]);
                        joined_at = Some(start);
                        at = nl + 1;
                        continue;
                    }
                }
                if joined_at.take().is_some() {
                    joined.extend_from_slice(line);
                    line = &joined;
                }
                let probe = if strip {
                    let mut k = 0;
                    while k < line.len() && line[k] == '\t' {
                        k += 1;
                    }
                    &line[k..]
                } else {
                    line
                };
                if chars_eq_str(probe, &delim) {
                    let end = if start > body_start { start - 1 } else { body_start };
                    at = nl.map_or(self.n, |nl| nl + 1);
                    break end;
                }
                joined.clear();
                match nl {
                    None => {
                        self.mark_unread("heredoc", body_start.saturating_sub(1));
                        at = self.n;
                        break self.n;
                    }
                    Some(nl) => {
                        at = nl + 1;
                    }
                }
            };
            self.i = at;
            // Without a quoted delimiter bash runs the substitutions in the body, whoever reads it.
            let mut k = body_start;
            while !literal && k < body_end {
                k = match self.s[k] {
                    '\\' => k + 2,
                    // A `$` at the body's end, and `$'`, are plain text here.
                    '$' if self.skip_cont(k + 1) >= body_end || self.at(self.skip_cont(k + 1)) == Some('\'') => k + 1,
                    _ => match self.expansion(k, Ctx::Heredoc, true) {
                        Ok(next) if next <= body_end => next,
                        Ok(_) | Err(Stop::Unfinished(_, _, _)) => {
                            self.mark_unread("heredoc", k);
                            break;
                        }
                        Err(stop) => return Err(stop),
                    },
                };
            }
            // Only the here-document that holds descriptor 0 once every redirection is done is what the command reads.
            if let (Some(command), true) = (command, stdin) {
                let mut body = String::new();
                push_slice(&mut body, &self.s, body_start, body_end);
                self.charge(body.len())?;
                self.out.commands[command].stdin_body = Some((body, literal));
                self.out.commands[command].stdin_body_line = Some(self.line_at(body_start));
            }
        }
        Ok(())
    }

    fn statements(&mut self) -> Step<()> {
        let mut words: Vec<Word> = Vec::new();
        let mut word_substs: Vec<Option<usize>> = Vec::new();
        let mut redirects: Vec<(String, Word)> = Vec::new();
        let mut docs: Vec<Doc> = Vec::new();
        let mut groups = Vec::new();
        loop {
            if self.i >= self.n {
                if self.local_routes && (!groups.is_empty() || !docs.is_empty()) {
                    return Err(Stop::Unfinished("group or heredoc", self.line_at(self.i), self.col_at(self.i)));
                }
                self.finish(
                    std::mem::take(&mut words),
                    std::mem::take(&mut word_substs),
                    std::mem::take(&mut redirects),
                    std::mem::take(&mut docs),
                    false,
                )?;
                self.folders.finish();
                self.out.cwd_opaque |= self.folders.opaque;
                return Ok(());
            }
            let c = self.s[self.i];
            if one_of(c, " \t\r") {
                self.i += 1;
            } else if c == '\\' && starts(&self.s, self.i, "\\\n") {
                self.i += 2;
            } else if c == '#' && (self.i == 0 || one_of(self.s[self.i - 1], " \t\n;&|(")) {
                self.i = find_char(&self.s, '\n', self.i).unwrap_or(self.n);
            } else if c == '\n' {
                self.i += 1;
                let command = self.finish(
                    std::mem::take(&mut words),
                    std::mem::take(&mut word_substs),
                    std::mem::take(&mut redirects),
                    std::mem::take(&mut docs),
                    false,
                )?;
                if self.cwd_chain {
                    self.chain_ended();
                }
                self.folders.end(true);
                self.attach(command);
                if !self.pending_docs.is_empty() {
                    self.heredoc_bodies()?;
                }
            } else if one_of(c, ";&|()") {
                if self.local_routes && c == '(' {
                    if self.at(self.i + 1) == Some('(') || !words.iter().all(group_prefix) {
                        return Err(Stop::Unfinished("unsupported group", self.line_at(self.i), self.col_at(self.i)));
                    }
                    groups.push(')');
                }
                if self.local_routes && c == ')' && groups.pop() != Some(')') {
                    return Err(Stop::Unfinished("unmatched parenthesis", self.line_at(self.i), self.col_at(self.i)));
                }
                let pipe = c == '|' && !starts(&self.s, self.i, "||");
                if one_of(c, "()")
                    || (c == '|' && !pipe)
                    || (c == '&' && !starts(&self.s, self.i, "&&") && !starts(&self.s, self.i, "&>"))
                {
                    self.out.cwd_control = true;
                }
                if c == '&' && starts(&self.s, self.i, "&>") {
                    let skip = 2 + usize::from(starts(&self.s, self.i, "&>>"));
                    self.redirect(&mut redirects, &mut docs, Some(skip), Some(">"), None)?;
                    continue;
                }
                let subshell = words.iter().all(loop_prefix) && self.at(self.i + 1) != Some('(');
                let command = self.finish(
                    std::mem::take(&mut words),
                    std::mem::take(&mut word_substs),
                    std::mem::take(&mut redirects),
                    std::mem::take(&mut docs),
                    pipe,
                )?;
                if pipe
                    && (command.is_some_and(|at| self.out.commands[at].program() == "cd")
                        || self.braces)
                {
                    self.out.cwd_control = true;
                }
                if self.cwd_chain && !starts(&self.s, self.i, "&&") {
                    self.chain_ended();
                }
                match c {
                    '|' if pipe => self.folders.pipe(),
                    '|' => self.folders.or(),
                    '&' if starts(&self.s, self.i, "&&") => self.folders.and(),
                    '&' => self.folders.background(),
                    ';' if !starts(&self.s, self.i, ";;") => self.folders.end(false),
                    '(' if subshell => {
                        self.mktemp_stack.push(self.mktemp_dirs.clone());
                        self.folders.open(Kind::Subshell, 0);
                    }
                    ')' => {
                        if let Some(saved) = self.mktemp_stack.pop() {
                            self.mktemp_dirs = saved;
                        }
                        self.folders.close(Kind::Subshell);
                    }
                    // A function's `()`, an array, an arithmetic command, a case's `;;`.
                    _ => self.folders.opaque = true,
                }
                self.attach(command);
                if starts(&self.s, self.i, ";;")
                    || starts(&self.s, self.i, "&&")
                    || starts(&self.s, self.i, "||")
                {
                    self.i += 2;
                } else {
                    self.i += 1;
                }
            } else if one_of(c, "<>") && self.at(self.i + 1) != Some('(') {
                self.redirect(&mut redirects, &mut docs, None, None, None)?;
            } else if let Some((fd, len)) = self.fd_prefix() {
                self.i += len;
                self.redirect(&mut redirects, &mut docs, None, None, Some(fd))?;
            } else {
                let start = self.i;
                let cmd_before = self.out.commands.len();
                let word = self.word()?;
                let subst = (self.out.commands.len() == cmd_before + 1).then_some(cmd_before);
                if self.local_routes && words.iter().all(group_prefix) && self.i == start + 1 {
                    match self.s[start] {
                        '{' => groups.push('}'),
                        '}' if groups.pop() != Some('}') => {
                            return Err(Stop::Unfinished("unmatched brace", self.line_at(start), self.col_at(start)));
                        }
                        _ => {}
                    }
                }
                if words.iter().all(loop_prefix) && slice(&self.s, start, self.i) == word.text {
                    self.loop_word(&word);
                    if !word.dynamic {
                        self.folder_word(&word.text);
                    }
                }
                self.note_word(&word)?;
                words.push(word);
                word_substs.push(subst);
            }
        }
    }

    fn attach(&mut self, command: Option<usize>) {
        for doc in std::mem::take(&mut self.docs_for_last) {
            self.pending_docs.push((command, doc));
        }
    }

    /// A descriptor prefix at `i` that starts a redirection, and its length: ASCII digits (`3<<EOF`, `10<file`,
    /// `00<x` is descriptor 0) or `{name}`, right before `<` or `>`. Past INT_MAX bash reads the digits as a word.
    fn fd_prefix(&self) -> Option<(Fd, usize)> {
        let i = self.i;
        if i > 0 && !one_of(self.s[i - 1], " \t\n;&|(") {
            return None;
        }
        // `2>(cmd)` is a word holding a process substitution, not a redirection.
        let redirects_at = |k: usize| self.at(k).is_some_and(|e| one_of(e, "<>")) && self.at(k + 1) != Some('(');
        let mut k = i;
        while self.at(k).is_some_and(|c| c.is_ascii_digit()) {
            k += 1;
        }
        if k > i {
            let fd = slice(&self.s, i, k).parse::<u64>().ok().filter(|&fd| fd <= i32::MAX as u64)?;
            return redirects_at(k).then_some((Fd::Num(fd), k - i));
        }
        if self.at(i) != Some('{') || !self.at(i + 1).is_some_and(ascii_name_start) {
            return None;
        }
        k = i + 2;
        while self.at(k).is_some_and(ascii_name) {
            k += 1;
        }
        (self.at(k) == Some('}') && redirects_at(k + 1)).then_some((Fd::Var, k + 1 - i))
    }

    /// What descriptor `fd` holds now.
    fn fd_get(&self, fd: u64) -> Src {
        self.fds.iter().rev().find(|(n, _)| *n == fd).map_or(Src::Inherited(fd), |&(_, src)| src)
    }

    /// Point descriptor `fd` (or `default` when the redirection names none) at `src`, as bash's dup2 does.
    fn fd_set(&mut self, fd: Option<Fd>, default: u64, src: Src) {
        let fd = match fd {
            None => default,
            Some(Fd::Num(n)) => n,
            // A fresh descriptor of 10 or more: none the command's standard input is.
            Some(Fd::Var) => return,
        };
        self.fds.retain(|(n, _)| *n != fd);
        self.fds.push((fd, src));
    }

    /// Whether a shell read since this reader started takes its script from an inherited standard input: a group's
    /// here-document (`{ bash; } <<EOF`) is what it runs.
    fn group_reads_stdin(&self) -> bool {
        self.out.commands[self.first.min(self.out.commands.len())..].iter().any(|c| {
            c.stdin_body.is_none() && SHELLS.contains(&c.program()) && shell_reads_stdin(c.args())
        })
    }

    fn redirect(
        &mut self,
        redirects: &mut Vec<(String, Word)>,
        docs: &mut Vec<Doc>,
        skip: Option<usize>,
        op: Option<&str>,
        fd: Option<Fd>,
    ) -> Step<()> {
        let mut op = op.map(str::to_string);
        match skip {
            None => {
                if starts(&self.s, self.i, "<<<") {
                    self.i += 3;
                    self.space();
                    let word = self.word()?;
                    self.heres.push(word);
                    self.fd_set(fd, 0, Src::Here(self.heres.len() - 1));
                    return Ok(());
                }
                if starts(&self.s, self.i, "<<") {
                    self.i += 2;
                    let after_op = self.skip_cont(self.i);
                    let strip = self.at(after_op) == Some('-');
                    if strip {
                        self.i = after_op + 1;
                    }
                    self.space();
                    let raw_start = self.i;
                    let delim = self.word()?;
                    let literal = delim_quoted(&self.s[raw_start..self.i]);
                    docs.push((delim.text, strip, literal, false));
                    self.fd_set(fd, 0, Src::Doc(docs.len() - 1));
                    return Ok(());
                }
                for spelled in ["<>", ">>", ">|", ">&", "<&", ">", "<"] {
                    if starts(&self.s, self.i, spelled) {
                        op = Some(spelled.to_string());
                        self.i += spelled.chars().count();
                        break;
                    }
                }
            }
            Some(skip) => self.i += skip,
        }
        self.space();
        let op = op.unwrap_or_default();
        let into = if op.starts_with('<') { 0 } else { 1 };
        if skip.is_some() {
            // `&>file`: standard output and error.
            self.fd_set(None, 1, Src::Other);
            self.fd_set(None, 2, Src::Other);
        }
        if self.i < self.n && !one_of(self.s[self.i], ";&|()\n") {
            let target = self.word()?;
            let dup = op == ">&" || op == "<&";
            if dup && !target.dynamic && target.text != "-" && py_isdigit(&target.text.replace('-', "")) {
                // `0<&3`, `0>&3`, `0<&3-`: the descriptor becomes a copy of what 3 holds now.
                let moved = target.text.strip_suffix('-');
                match moved.unwrap_or(&target.text).parse::<u64>() {
                    Ok(from) => {
                        let src = self.fd_get(from);
                        self.fd_set(fd, into, src);
                        if moved.is_some() {
                            self.fd_set(Some(Fd::Num(from)), from, Src::Other);
                        }
                    }
                    Err(_) => self.fd_set(fd, into, Src::Other),
                }
            } else if dup && fd.is_none() && op == ">&" && target.text != "-" {
                // `>&file`: standard output and error.
                self.fd_set(None, 1, Src::Other);
                self.fd_set(None, 2, Src::Other);
            } else if skip.is_none() {
                self.fd_set(fd, into, if target.subst { Src::Subst } else { Src::Other });
            }
            if !dup || !py_isdigit(&target.text.replace('-', "")) {
                redirects.push((op, target));
            }
        } else if skip.is_none() {
            self.fd_set(fd, into, Src::Other);
        }
        Ok(())
    }

    fn space(&mut self) {
        while self.i < self.n {
            if one_of(self.s[self.i], " \t") {
                self.i += 1;
            } else if starts(&self.s, self.i, "\\\n") {
                self.i += 2;
            } else {
                break;
            }
        }
    }

    fn note_word(&mut self, word: &Word) -> Step<()> {
        loop {
            match self.head {
                Head::Keywords if !word.dynamic && KEYWORDS.contains(&word.text.as_str()) => {
                    return Ok(());
                }
                Head::Keywords => self.head = Head::Assigns,
                Head::Assigns if assign_match(&word.text).is_some() => return Ok(()),
                Head::Assigns => {
                    let name = word.text.rsplit('/').next().unwrap_or("");
                    let other = !word.dynamic
                        && (wrapper(name).is_some()
                            || matches!(
                                word.text.as_str(),
                                "for" | "export" | "declare" | "local" | "readonly" | "typeset"
                            ));
                    self.head = if other { Head::Other } else { Head::Plain };
                    if !other {
                        let first = word_floor(word);
                        self.pending += first;
                        return self.charge(first);
                    }
                    return Ok(());
                }
                Head::Plain => {
                    let both = 2 * word_floor(word);
                    self.pending += both;
                    return self.charge(both);
                }
                Head::Other => return Ok(()),
            }
        }
    }

    fn finish(
        &mut self,
        words: Vec<Word>,
        word_substs: Vec<Option<usize>>,
        redirects: Vec<(String, Word)>,
        docs: Vec<Doc>,
        piped: bool,
    ) -> Step<Option<usize>> {
        let mut docs = docs;
        let mut heres = std::mem::take(&mut self.heres);
        let stdin = self.fd_get(0);
        let stdout_redirected = self.fd_get(1) != Src::Inherited(1);
        let held = std::mem::take(&mut self.fds);
        let reserved = |w: &Word| !w.dynamic && KEYWORDS.contains(&w.text.as_str());
        let simple = !redirects.is_empty() || !words.iter().all(reserved);
        let command = if !words.is_empty() || !redirects.is_empty() {
            self.command(words, word_substs, redirects)?
        } else {
            None
        };
        if let Some(at) = command {
            self.out.commands[at].stdout_redirected = stdout_redirected;
        }
        if simple {
            self.folders.simple();
        }
        self.stdin(command, stdin, &held, &mut docs, &mut heres)?;
        self.docs_for_last = docs;
        self.pending = 0;
        self.head = Head::Keywords;
        if let (Some(at), Some(from)) = (command, self.pipe_from) {
            self.out.commands[at].piped_from = Some(from);
        }
        self.pipe_from = if piped { command } else { None };
        // `cmd | ( bash )`: the subshell's commands read the pipe too.
        self.piped = piped || (self.piped && command.is_none() && self.at(self.i) == Some('('));
        Ok(command)
    }

    /// Give the command just read the body its descriptor 0 holds once every redirection is done, in bash's order
    /// (`bash <<EOF <<<'x'` runs x; `bash 3<<EOF` reads no here-document). Where a shell's script comes from a text
    /// this reader cannot pin to it (a body through a path, a process substitution, a pipe, an `exec`'s descriptor),
    /// the reading is marked unread.
    fn stdin(
        &mut self,
        command: Option<usize>,
        stdin: Src,
        held: &[(u64, Src)],
        docs: &mut [Doc],
        heres: &mut [Word],
    ) -> Step<()> {
        let bodies = !docs.is_empty() || !heres.is_empty();
        // The descriptors this command's redirections point at a text bash feeds it.
        let fed = held
            .iter()
            .filter(|(_, src)| matches!(src, Src::Doc(_) | Src::Here(_) | Src::Subst))
            .map(|&(fd, _)| fd);
        let simple = command.filter(|&at| !self.out.commands[at].words.is_empty());
        let Some(at) = simple else {
            if matches!(stdin, Src::Doc(_) | Src::Here(_) | Src::Subst) && self.group_reads_stdin() {
                self.mark_unread("group stdin", self.i);
            }
            // `exec 3< <(cmd)`, `exec <<EOF`: what the descriptors hold now reaches every later command.
            if command.is_some_and(|at| self.out.commands[at].wrapped.iter().any(|w| w == "exec")) {
                self.exec_fed.extend(fed);
            }
            return Ok(());
        };
        let fed = fed.count() > 0;
        let (reads, script_fd, script_subst) = {
            let shell = &self.out.commands[at];
            let program = shell.program();
            let runs_script = SHELLS.contains(&program) || matches!(program, "source" | ".");
            let reads = SHELLS.contains(&program) && shell_reads_stdin(shell.args());
            let script_fd = runs_script && shell.args().iter().any(|w| !w.dynamic && fd_path(&w.text));
            // `bash <(cmd)`, `source /<(cmd)`: the script is what cmd prints. A dynamic operand may be an option, so any
            // substitution after it counts.
            let operand = if runs_script { script_operand(program, shell.args()) } else { None };
            let script_subst = operand.is_some_and(|w| w.dynamic) && shell.args().iter().any(|w| w.subst);
            (reads, script_fd, script_subst)
        };
        if script_fd && (bodies || fed || !self.exec_fed.is_empty()) {
            // `bash /dev/stdin <<EOF`, `source /dev/fd/3 3< <(cmd)`: the script is a body read through a path.
            self.mark_unread("script from a descriptor", self.i);
        }
        if script_subst {
            self.mark_unread("script from a substitution", self.i);
        }
        match stdin {
            Src::Doc(k) => docs[k].3 = true,
            Src::Here(k) => {
                let word = std::mem::take(&mut heres[k]);
                self.charge(word.text.len())?;
                if word.dynamic && reads {
                    self.mark_unread("here-string", self.i);
                }
                self.out.commands[at].stdin_body = Some((word.text, !word.dynamic));
            }
            // `bash < <(cmd)`: the script is what cmd prints.
            Src::Subst if reads => self.mark_unread("stdin from a substitution", self.i),
            // `cmd | bash`: the script is what cmd prints.
            Src::Inherited(0) if reads && self.piped => self.mark_unread("stdin from a pipe", self.i),
            // `exec < <(cmd); bash`: the script is what an earlier `exec` put on the descriptor.
            Src::Inherited(n) if reads && self.exec_fed.contains(&n) => {
                self.mark_unread("stdin from exec", self.i);
            }
            Src::Inherited(0) => {}
            Src::Inherited(_) | Src::Other | Src::Subst => {
                if bodies && reads {
                    self.mark_unread("stdin redirect", self.i);
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, mut command: Command) -> Step<usize> {
        command.before_opaque = self.depth == 0 && self.folders.settled_so_far() && !self.out.cwd_opaque && !self.out.cwd_unsettled;
        let text = |t: &Option<String>| t.as_ref().map_or(0, String::len);
        let words: usize = command.words.iter().map(word_floor).sum::<usize>()
            + command.args().iter().map(word_floor).sum::<usize>();
        let redirects: usize = command
            .redirects
            .iter()
            .map(|(op, w)| op.len() + word_floor(w))
            .sum();
        let assigns: usize = command
            .assigns
            .iter()
            .map(|(k, w)| k.len() + word_floor(w))
            .sum();
        let wrapped: usize = command.wrapped.iter().map(String::len).sum();
        let cwds: usize = command
            .cwds
            .iter()
            .flatten()
            .map(|c| c.as_ref().map_or(0, String::len))
            .sum();
        let reached: usize = command.cwd_reached.iter().map(String::len).sum();
        let whole = COMMAND_FLOOR
            + words
            + redirects
            + assigns
            + wrapped
            + cwds
            + reached
            + text(&command.cwd)
            + text(&command.host);
        let charged = std::mem::take(&mut self.pending);
        self.charge(whole.saturating_sub(charged))?;
        self.out.commands.push(command);
        Ok(self.out.commands.len() - 1)
    }

    fn charge(&mut self, bytes: usize) -> Step<()> {
        self.out.floor = self.out.floor.saturating_add(bytes);
        if self.out.floor > self.out.cap {
            return Err(Stop::Cap);
        }
        Ok(())
    }

    fn command(
        &mut self,
        words: Vec<Word>,
        word_substs: Vec<Option<usize>>,
        redirects: Vec<(String, Word)>,
    ) -> Step<Option<usize>> {
        let mut i = 0;
        while i < words.len() && !words[i].dynamic && KEYWORDS.contains(&words[i].text.as_str()) {
            let t = words[i].text.as_str();
            if self.local_routes && matches!(t, "case" | "function" | "coproc") {
                return Err(Stop::Unfinished("unsupported shell form", self.line_at(self.i), self.col_at(self.i)));
            }
            if t == "function" && words[i + 1..].iter().any(|w| moves(&w.text)) {
                // `function f { cd A; }` on one line: the cd is read as a word, never as a command.
                self.unseen();
            }
            if !matches!(t, "time" | "!" | "{" | "}") {
                self.out.cwd_control = true;
            } else if matches!(t, "{" | "}") {
                self.braces = true;
                if self.piped {
                    self.out.cwd_control = true;
                }
            }
            if matches!(t, "while" | "until") {
                self.out.loops += 1;
            }
            if t == "time"
                && i + 1 < words.len()
                && !words[i + 1].dynamic
                && matches!(words[i + 1].text.as_str(), "-p" | "--")
            {
                i += 1;
            }
            i += 1;
        }
        let mut assigns = Assigns::default();
        let mut assign_substs: Vec<(String, Option<usize>)> = Vec::new();
        while i < words.len() {
            let Some((name, end)) = assign_match(&words[i].text) else {
                break;
            };
            let value = Word::plain(after(&words[i].text, end), words[i].dynamic, words[i].glob);
            assign_substs.push((name.clone(), word_substs.get(i).copied().flatten()));
            assigns.set(name, value);
            i += 1;
        }
        self.charge(assigns.iter().map(|(_, w)| word_floor(w)).sum())?;
        self.out
            .assigned
            .extend(assigns.iter().map(|(_, w)| w.clone()));
        let mut head = words;
        let mut head_substs = word_substs;
        if i > 0 {
            head.drain(..i);
            head_substs.drain(..i.min(head_substs.len()));
        }
        if self.local_routes
            && head
                .first()
                .is_some_and(|w| !w.dynamic && matches!(w.text.as_str(), "for" | "select" | "[["))
        {
            return Err(Stop::Unfinished("unsupported shell form", self.line_at(self.i), self.col_at(self.i)));
        }
        if head.first().is_some_and(|w| w.text == "for" && !w.dynamic) {
            self.out.cwd_control = true;
            if let Some(var) = head.get(1) {
                self.var_set(&var.text, "");
                self.mktemp_dirs.remove(&var.text);
                self.dynamic_vars.insert(var.text.clone());
            }
            if let Some(frame) = self.loop_frames.last_mut() {
                if frame.kind == "for" && frame.first.is_none() && frame.items.is_none() && head.len() >= 3 && head[2].text == "in" {
                    frame.items = Some(head[3..].to_vec());
                }
            }
            if head.len() > 3 && head[2].text == "in" {
                self.charge(head[3..].iter().map(word_floor).sum())?;
                self.out.assigned.extend(head[3..].iter().cloned());
                let literals: Vec<&str> = head[3..]
                    .iter()
                    .filter(|w| !w.dynamic)
                    .map(|w| w.text.as_str())
                    .collect();
                if !literals.is_empty() && !self.out.bound.contains_key(&head[1].text) {
                    let pick = literals
                        .iter()
                        .find(|t| t.starts_with('-') || t.contains([' ', '\t', '\n']))
                        .unwrap_or(&literals[0])
                        .to_string();
                    self.out.bound.insert(head[1].text.clone(), pick);
                }
            }
            return Ok(None);
        }
        if head.is_empty() {
            for (name, value) in assigns.iter() {
                let subst = assign_substs.iter().rev().find(|(n, _)| n == name).and_then(|(_, s)| *s);
                if !value.dynamic {
                    let mut text = value.text.clone();
                    if text == "~" || text.starts_with("~/") {
                        if let Some(home) = self.environ.get("HOME") {
                            text = format!("{home}{}", &text[1..]);
                        }
                    }
                    self.out.bound.insert(name.clone(), text);
                    self.mktemp_dirs.remove(name);
                    self.dynamic_vars.remove(name);
                } else {
                    self.out.bound.remove(name);
                    self.dynamic_vars.insert(name.clone());
                    if let Some(dir) = self.mktemp_dir_from_assign(&value.text, subst) {
                        self.mktemp_dirs.insert(name.clone(), dir);
                    } else {
                        self.mktemp_dirs.remove(name);
                    }
                }
                self.var_set(name, &value.text);
            }
            if !redirects.is_empty() {
                let mut command = Command::new(
                    Vec::new(),
                    assigns,
                    redirects,
                    self.cwd.clone(),
                    self.origin,
                    self.host.clone(),
                );
                self.place(&mut command);
                return Ok(Some(self.push(command)?));
            }
            return Ok(None);
        }
        if !head[0].dynamic
            && matches!(
                head[0].text.as_str(),
                "export" | "declare" | "local" | "readonly" | "typeset"
            )
        {
            for (idx, w) in head[1..].iter().enumerate() {
                if let Some((name, end)) = assign_match(&w.text) {
                    let value = after(&w.text, end);
                    let (var, said) = (name.clone(), value.clone());
                    let word = Word::plain(value.clone(), w.dynamic, w.glob);
                    self.charge(word_floor(&word))?;
                    self.out.assigned.push(word);
                    if !w.dynamic {
                        self.out.bound.insert(name.clone(), value);
                        self.mktemp_dirs.remove(&name);
                        self.dynamic_vars.remove(&name);
                    } else {
                        self.out.bound.remove(&name);
                        self.dynamic_vars.insert(name.clone());
                        let subst = head_substs.get(idx + 1).copied().flatten();
                        if let Some(dir) = self.mktemp_dir_from_assign(&value, subst) {
                            self.mktemp_dirs.insert(name, dir);
                        } else {
                            self.mktemp_dirs.remove(&name);
                        }
                    }
                    self.var_set(&var, &said);
                }
            }
            return Ok(None);
        }
        let mut command = Command::new(
            head,
            assigns,
            redirects,
            self.cwd.clone(),
            self.origin,
            self.host.clone(),
        );
        self.place(&mut command);
        self.unwrap(&mut command)?;
        let args = command.args();
        if match command.program() {
            // `enable -n cd` takes the builtin away; `chdir` is dash's cd.
            "pushd" | "popd" | "source" | "." | "chdir" | "enable" => true,
            "trap" | "alias" | "mapfile" | "readarray" => args.iter().any(|w| may_move(&w.text)),
            "shopt" => args.iter().any(|w| w.text == "autocd" || w.text.starts_with('$')),
            // A text this reader does not get to read may hold any cd.
            "eval" => self.depth >= self.max_depth || args.iter().any(|w| w.dynamic || w.glob),
            name if SHELLS.contains(&name) => args.iter().any(|w| w.text == "autocd"),
            // `X='cd /'; $X`: a variable of the text stands for the program.
            _ => command.words.first().is_some_and(|w| w.dynamic || w.split) && self.out.assigned.iter().any(|w| opens_with_move(&w.text)),
        } {
            self.unseen();
        }
        if command.program() == "eval" {
            self.out.cwd_control = true;
            self.out.cwd_opaque = true;
        }
        if matches!(command.program(), "read" | "unset" | "printf" | "mapfile" | "readarray" | "getopts") {
            command.args().iter().for_each(|w| self.var_set(&w.text, ""));
        }
        if command.program() == "git" {
            // Where `mktemp` failed, `$d/sub` is `/sub`, any folder at all: the parent must be there for it too.
            let made = command.args().iter().filter_map(|w| self.resolve_mktemp_cd(w).map(|(dir, _, need)| (w.text.clone(), dir, need)));
            command.made_dirs = made.collect();
        }
        if command.program() == "read" {
            for w in command.args() {
                if !w.dynamic && !w.text.starts_with('-') {
                    self.mktemp_dirs.remove(&w.text);
                    self.dynamic_vars.insert(w.text.clone());
                }
            }
        }
        if command.program() == "set" || SHELLS.contains(&command.program()) {
            self.out.cd_physical |= sets_physical(command.args());
        }
        if command.program() == "set"
            && command.wrapped.iter().all(|w| matches!(w.as_str(), "command" | "builtin"))
        {
            update_errexit(&mut self.folders, command.args());
        }
        if command.program() == "cd" {
            self.out.cwd_change = true;
            // `env cd A` moves a child, not this shell; `cd A B` and a cd whose redirection fails move nothing.
            let sure = command.wrapped.iter().all(|w| matches!(w.as_str(), "command" | "builtin" | "time"))
                && command.args().iter().filter(|w| !w.text.starts_with('-')).count() < 2
                && command.redirects.iter().all(|(op, w)| op.starts_with("<<") || w.text == "/dev/null");
            if self.piped {
                self.out.cwd_control = true;
            }
            self.cwd_chain = true;
            self.cwd_after_chain = false;
            if command.words.len() > 3
                || command
                    .args()
                    .iter()
                    .any(|w| w.text.starts_with('-') && w.text != "--")
            {
                self.out.cwd_unsettled = true;
            }
            if command.words.len() <= 3 {
                let operand = command.words[1..].iter().find(|w| !w.text.starts_with('-'));
                let dash_target = operand.is_none()
                    && command.args().iter().any(|w| w.text == "-");
                // The folder its words name is not where it lands, or not surely.
                let astray = operand.is_some_and(|w| {
                    let first = w.text.split('/').next().unwrap_or("");
                    self.out.cd_searches && !matches!(first, "." | "..") && !w.text.starts_with('/')
                        || self.out.cd_physical && w.text.split('/').any(|part| part == "..")
                });
                if astray || operand.is_some_and(|w| w.literal_prefix.is_some() || w.glob) {
                    // Unsettled from here on: the commands before it keep their folders.
                    self.out.cwd_control = true;
                }
                self.cwd = match operand {
                    None if dash_target => None,
                    None => self.environ.get("HOME").cloned(),
                    Some(w) if astray || w.dynamic || self.cwd.is_none() && !w.text.starts_with('/') => None,
                    Some(w) => {
                        let base = self.cwd.as_deref().filter(|c| !c.is_empty()).unwrap_or("/");
                        Some(normpath(&join(base, &w.text)))
                    }
                };
                let mktemp_hit = operand.and_then(|w| self.resolve_mktemp_cd(w));
                if let Some((resolved, probe_parent, _)) = mktemp_hit {
                    if let Some(ref parent) = probe_parent {
                        self.out.cd_needs.insert(resolved.clone(), parent.clone());
                    }
                    self.cd(Some(resolved), None, sure, probe_parent.as_deref());
                } else {
                    let (target, unknown_label) = match operand {
                        None if dash_target => (None, Some("-")),
                        // A `~` still spelled is another user's home, or this one's with no HOME told.
                        Some(w) if astray || w.dynamic || w.glob || w.text.starts_with('~') => {
                            (None, Some(w.text.as_str()))
                        }
                        None => (self.cwd.clone(), None),
                        Some(w) => (Some(w.text.clone()), None),
                    };
                    self.cd(target, unknown_label, sure, None);
                }
            } else {
                let label = command.args().iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                self.cd(None, (!label.is_empty()).then_some(label.as_str()), sure, None);
            }
        }
        let at = self.push(command)?;
        self.reread(at)?;
        if std::mem::take(&mut self.each_item) {
            // `xargs -I`/`-n 1`/`-L 1` runs the command once per input item: a loop with no keyword of its own.
            let end = self.out.commands.len();
            self.out.loop_bodies.push(LoopBody { kind: "xargs", items: None, first: at, end });
        }
        Ok(Some(at))
    }

    fn unwrap(&mut self, command: &mut Command) -> Step<()> {
        let mut wrapped = Vec::new();
        let mut all = std::mem::take(&mut command.words);
        let mut base = 0;
        while all.get(base).is_some_and(|w| !w.dynamic) {
            let name = all[base].text.rsplit('/').next().unwrap_or("").to_string();
            let Some(spec) = wrapper(&name) else { break };
            if name == "command" && looks_up(&all[base..]) {
                break;
            }
            let mut j = 1;
            let mut count = spec.count;
            let mut options = true;
            while base + j < all.len() {
                let words = &all[base..];
                let w = &words[j];
                let t = w.text.as_str();
                if self.local_routes {
                    if (w.dynamic || w.glob) && !(spec.assigns && assign_match(t).is_some()) {
                        return Err(Stop::Unfinished("wrapper operand", self.line_at(self.i), self.col_at(self.i)));
                    }
                    if options
                        && name == "env"
                        && (wrapper_short_opt(&spec, t, 'S').is_some()
                            || t.split('=').next() == Some("--split-string"))
                    {
                        return Err(Stop::Unfinished("env split string", self.line_at(self.i), self.col_at(self.i)));
                    }
                }
                if options
                    && name == "env"
                    && (matches!(t, "--chdir" | "--split-string")
                        || t.starts_with("--chdir=")
                        || t.starts_with("--split-string=")
                        || wrapper_short_opt(&spec, t, 'C').is_some()
                        || wrapper_short_opt(&spec, t, 'S').is_some())
                {
                    self.out.cwd_unsettled = true;
                }
                if options
                    && name == "sudo"
                    && (t.starts_with("--chdir") || wrapper_short_opt(&spec, t, 'D').is_some())
                {
                    self.out.cwd_unsettled = true;
                }
                if options && name == "env" {
                    if let Some((text, dynamic, used)) = env_split_operand(&spec, words, j) {
                        // `env -S STRING` runs the words its string splits into: they take its place.
                        let (parts, exact) = env_split(&text, dynamic);
                        if !exact {
                            self.mark_unread("env split string", self.i);
                        }
                        let at = base + j;
                        all.splice(at..(at + used).min(all.len()), parts);
                        continue;
                    }
                }
                if options && t == "--" {
                    j += 1;
                    if !self.local_routes {
                        break;
                    }
                    options = false;
                    continue;
                }
                if options && t.starts_with('-') && t.chars().count() > 1 {
                    if name == "xargs" && xargs_each(t, words.get(j + 1).map(|w| w.text.as_str())) {
                        self.each_item = true;
                    }
                    j += if wrapper_takes_next(&spec, t) { 2 } else { 1 };
                    continue;
                }
                if spec.assigns {
                    if let Some((key, end)) = assign_match(t) {
                        let value = Word::plain(after(t, end), w.dynamic, false);
                        command.assigns.set(key, value);
                        j += 1;
                        continue;
                    }
                }
                if count > 0 {
                    count -= 1;
                    j += 1;
                    continue;
                }
                break;
            }
            wrapped.push(name);
            base = (base + j).min(all.len());
        }
        if base > 0 {
            all.drain(..base);
        }
        command.words = all;
        command.wrapped = wrapped;
        Ok(())
    }

    fn reread(&mut self, at: usize) -> Step<()> {
        let command = &self.out.commands[at];
        let prog = command.program();
        if !SHELLS.contains(&prog) && prog != "ssh" && prog != "eval" {
            return Ok(());
        }
        let name = prog.to_string();
        let args: Vec<Word> = command.args().to_vec();
        if SHELLS.contains(&name.as_str()) {
            let mut k = 0;
            while let Some(w) = args.get(k) {
                let t = w.text.as_str();
                if self.local_routes {
                    if w.dynamic || w.glob {
                        return Err(Stop::Unfinished("shell option", self.line_at(self.i), self.col_at(self.i)));
                    }
                    if t == "--" || t == "-" || t.len() < 2 || !t.starts_with(['-', '+']) {
                        break;
                    }
                }
                if t.starts_with('-') && !t.starts_with("--") && t.contains('c') {
                    // The command string is the first operand after -c's options: `bash -c -- 'git push'`,
                    // `bash -c - 'git push'`, `bash -oc pipefail 'git push'`, and `bash -c -e 'git push'`
                    // run git push, never `--`, `-`, `pipefail`, or `-e`.
                    let mut m = k + 1 + shell_valued_count(t);
                    while let Some(o) = args.get(m).filter(|o| !o.dynamic) {
                        if o.text == "--" || o.text == "-" {
                            m += 1;
                            break;
                        }
                        if o.text.len() < 2 || !o.text.starts_with(['-', '+']) {
                            break;
                        }
                        m += 1 + shell_valued_count(&o.text);
                    }
                    match args.get(m) {
                        Some(text) if text.dynamic || (self.local_routes && text.glob) => {
                            self.mark_unread("shell text", self.i);
                        }
                        Some(text) => {
                            let nls = text.text.bytes().filter(|&b| b == b'\n').count();
                            let start_line = self.line_at(self.i).saturating_sub(nls).max(self.base_line);
                            self.nested(chars_exact(&text.text), "shell-c", None, start_line)?;
                        }
                        None if self.local_routes => return Err(Stop::Unfinished("shell text", self.line_at(self.i), self.col_at(self.i))),
                        None => {}
                    }
                    return Ok(());
                }
                k += 1 + shell_valued_count(t);
            }
        } else if name == "ssh" {
            let local_commands = ssh_local_commands(&args, self.local_routes)
                .ok_or_else(|| Stop::Unfinished("ssh local option", self.line_at(self.i), self.col_at(self.i)))?;
            let line = self.line_at(self.i);
            for local in local_commands {
                self.nested(local.chars().collect(), "shell-c", None, line)?;
            }
            let rest = ssh_command(&args);
            if !rest.is_empty() {
                self.nested(rest.chars().collect(), "remote", ssh_host(&args), line)?;
            }
        } else if name == "eval" {
            if args.iter().any(|w| w.dynamic) {
                self.mark_unread("eval", self.i);
            }
            // `eval -- TEXT`: the `--` ends eval's options and is no part of the text it runs.
            let skip = usize::from(args.first().is_some_and(|w| !w.dynamic && w.text == "--"));
            let text = args[skip..]
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let nls = text.bytes().filter(|&b| b == b'\n').count();
            let start_line = self.line_at(self.i).saturating_sub(nls).max(self.base_line);
            self.nested(text.chars().collect(), "shell-c", None, start_line)?;
        }
        Ok(())
    }
}

/// The string of an `env -S` / `--split-string` option at `words[j]` (including bundled short flags such as
/// `-vS` or `-iS`): its text, whether it is dynamic, and how many words the option and its string take.
fn env_split_operand(spec: &Wrapper, words: &[Word], j: usize) -> Option<(String, bool, usize)> {
    let w = words.get(j)?;
    let t = w.text.as_str();
    if w.dynamic && !t.starts_with('-') {
        return None;
    }
    if t == "--split-string" {
        let value = words.get(j + 1)?;
        return Some((value.text.clone(), value.dynamic, 2));
    }
    if let Some(rest) = t.strip_prefix("--split-string=") {
        return Some((rest.to_string(), w.dynamic, 1));
    }
    let rest = wrapper_short_opt(spec, t, 'S')?;
    if rest.is_empty() {
        let value = words.get(j + 1)?;
        Some((value.text.clone(), value.dynamic, 2))
    } else {
        Some((rest.to_string(), w.dynamic, 1))
    }
}

/// Parent directory of a normalized absolute path (`"/tmp/pnc.XXXXXX"` -> `"/tmp"`, `"/x"` -> `"/"`).
fn parent_dir(path: &str) -> String {
    match path.rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
    }
}

/// Update `folders.errexit` from a `set` builtin's arguments up to `--`.
fn update_errexit(folders: &mut Folders, args: &[Word]) {
    let mut k = 0;
    while let Some(w) = args.get(k) {
        if w.dynamic {
            folders.set_errexit(false);
            return;
        }
        let t = w.text.as_str();
        if t == "--" {
            break;
        }
        if t == "-o" {
            if let Some(opt) = args.get(k + 1) {
                if opt.dynamic {
                    folders.set_errexit(false);
                    return;
                }
                if opt.text == "errexit" {
                    folders.set_errexit(true);
                }
                k += 2;
                continue;
            }
        } else if t == "+o" {
            if let Some(opt) = args.get(k + 1) {
                if opt.dynamic || opt.text == "errexit" {
                    folders.set_errexit(false);
                }
                k += 2;
                continue;
            }
        } else if t.starts_with('-') && !t.starts_with("--") && t.len() > 1 {
            if t[1..].contains('e') {
                folders.set_errexit(true);
            }
            if t[1..].contains('o') {
                if let Some(opt) = args.get(k + 1) {
                    if opt.dynamic {
                        folders.set_errexit(false);
                        return;
                    }
                    if opt.text == "errexit" {
                        folders.set_errexit(true);
                    }
                    k += 2;
                    continue;
                }
            }
        } else if t.starts_with('+') && !t.starts_with("++") && t.len() > 1 {
            if t[1..].contains('e') {
                folders.set_errexit(false);
            }
            if t[1..].contains('o') {
                if let Some(opt) = args.get(k + 1) {
                    if opt.dynamic || opt.text == "errexit" {
                        folders.set_errexit(false);
                    }
                    k += 2;
                    continue;
                }
            }
        }
        k += 1;
    }
}

/// Whether these options of `set` or of a shell turn on `physical`, or may (`set $OPTS`).
fn sets_physical(args: &[Word]) -> bool {
    args.iter().take_while(|w| w.dynamic || w.text != "--").any(|w| {
        let flags = w.text.starts_with('-') && !w.text.starts_with("--");
        w.text == "physical" || flags && w.text.contains('P') || w.dynamic && !w.text.starts_with('/')
    })
}

/// Whether `word` names what moves a shell, or runs a text that may.
fn is_move(word: &str) -> bool {
    matches!(word, "cd" | "chdir" | "pushd" | "popd" | "source" | "eval")
}

/// Whether `text` holds such a word anywhere.
fn moves(text: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.'))).any(is_move)
}

/// Whether a text a builtin runs later (a trap's, an alias's, a callback's) may move the shell: it names a move, or runs
/// `. FILE` or a variable.
fn may_move(text: &str) -> bool {
    let body = text.split_once('=').map_or(text, |(_, value)| value);
    let runs = |part: &str| {
        let part = part.trim_start_matches([' ', '\t', '"', '\'']);
        part.starts_with('$') || part.starts_with(". ")
    };
    moves(text) || runs(text) || body.split([';', '&', '|', '\n', '(', '{']).any(runs)
}

/// Whether a variable's value, standing where a program does, is a move: the shell splits it into words and no more.
fn opens_with_move(value: &str) -> bool {
    value.split_whitespace().map(|w| w.trim_start_matches('(')).find(|w| !matches!(*w, "" | "command" | "builtin")).is_some_and(is_move)
}

/// A path that opens one of the process's own descriptors (`/dev/stdin`, `/dev/fd/3`, `/proc/self/fd/0`).
fn fd_path(text: &str) -> bool {
    matches!(text, "/dev/stdin" | "/dev/fd" | "/dev/fd/")
        || text.starts_with("/dev/fd/")
        || (text.starts_with("/proc/") && text.contains("/fd/"))
}

fn docs_settle(out: &mut Read, max_depth: usize, max_paren_frames: usize) -> Step<()> {
    let empty = BTreeMap::new();
    let mut i = 0;
    while i < out.commands.len() {
        let command = &out.commands[i];
        i += 1;
        let Some((body, _)) = &command.stdin_body else {
            continue;
        };
        let name = command.program();
        if SHELLS.contains(&name) && shell_reads_stdin(command.args()) {
            let origin = if command.origin == "remote" {
                "remote"
            } else {
                "heredoc"
            };
            let (text, cwd, host, after_chain, body_line, unknown_cd) = (
                chars_exact(body),
                command.cwd.clone(),
                command.host.clone(),
                command.cwd_unsettled,
                command.stdin_body_line.unwrap_or(1),
                command.cwd_unknown_cd.clone(),
            );
            let cwds = command
                .cwds
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| vec![None]);
            let mut nested = Reader::new(
                text,
                out,
                &empty,
                origin,
                1,
                cwd,
                max_depth,
                max_paren_frames,
                host,
            );
            nested.base_line = body_line;
            nested.cwd_after_chain = after_chain;
            nested.folders = Folders::new(Dirs::of(cwds));
            nested.folders.own = true;
            if let Some(cd) = unknown_cd {
                nested.folders.here.unknown_cd = Some(cd);
            }
            nested.statements()?;
        } else if INTERPRETERS.contains(&name) {
            out.scripts.push((name.to_string(), body.clone()));
        }
    }
    Ok(())
}

/// Where a simple command opening with `words` (`["git", "grep"]`) starts in `text`, as `(start, end)` byte spans of
/// those words: at the text's start or after `;`, `&`, `|`, a newline, `(` or `{`, outside quotes, the words apart by
/// blanks and the last ending at a blank, a separator or the end. None when the text holds what this scan does not follow
/// (a command substitution, a backtick, a here-document, a comment, an open quote), so a caller splicing at a span never
/// lands inside one. A lexical scan for a caller that rewrites those words in place: [`read`] is the reading of what runs.
pub fn spans_opening(text: &str, words: &[&str]) -> Option<Vec<(usize, usize)>> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut at_start = true;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if at_start {
            if c == b' ' || c == b'\t' {
                i += 1;
                continue;
            }
            at_start = false;
            if let Some(end) = words_at(b, i, words) {
                out.push((i, end));
                i = end;
                continue;
            }
            if c == b'#' {
                return None;
            }
        }
        match c {
            b'\\' => i += 1,
            b'\'' => i = i + 1 + b[i + 1..].iter().position(|&q| q == b'\'')?,
            b'"' => {
                let mut j = i + 1;
                loop {
                    match *b.get(j)? {
                        b'\\' => j += 1,
                        b'"' => break,
                        b'`' => return None,
                        b'$' if b.get(j + 1) == Some(&b'(') => return None,
                        _ => {}
                    }
                    j += 1;
                }
                i = j;
            }
            b'`' => return None,
            b'$' if b.get(i + 1) == Some(&b'(') => return None,
            b'<' if b.get(i + 1) == Some(&b'<') => return None,
            b'#' if i > 0 && matches!(b[i - 1], b' ' | b'\t') => return None,
            b';' | b'&' | b'|' | b'\n' | b'(' | b'{' => at_start = true,
            _ => {}
        }
        i += 1;
    }
    Some(out)
}

/// The end of `words` opening `b[i..]`, blank-separated, the last ending at a blank, a separator or the end.
fn words_at(b: &[u8], mut i: usize, words: &[&str]) -> Option<usize> {
    for (n, word) in words.iter().enumerate() {
        if n > 0 {
            let gap = b.get(i..)?.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
            if gap == 0 {
                return None;
            }
            i += gap;
        }
        if !b.get(i..)?.starts_with(word.as_bytes()) {
            return None;
        }
        i += word.len();
    }
    (!words.is_empty() && b.get(i).is_none_or(|c| matches!(c, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b')'))).then_some(i)
}

/// Read one command text with default recursion depth and unbounded JSON size.
pub fn read(
    text: &str,
    cwd: Option<&str>,
    environ: &BTreeMap<String, String>,
    max_depth: usize,
) -> Read {
    let cfg = ShellReadConfig {
        max_depth,
        max_bytes: usize::MAX,
        ..ShellReadConfig::default()
    };
    match read_with_config(text, cwd, environ, cfg) {
        Ok(read) => read,
        Err(_) => unreachable!("no answer passes usize::MAX bytes"),
    }
}

/// Read one command text under explicit [`ShellReadConfig`] bounds.
pub fn read_with_config(
    text: &str,
    cwd: Option<&str>,
    environ: &BTreeMap<String, String>,
    cfg: ShellReadConfig,
) -> Result<Read, OverCap> {
    read_inner(text, cwd, environ, cfg, false)
}

/// Read definite local command routes. Opaque substitutions and remote text
/// do not contribute routes, and ambiguous local syntax is marked unread.
pub fn read_local_routes(text: &str, cfg: ShellReadConfig) -> Result<Read, OverCap> {
    read_inner(text, None, &BTreeMap::new(), cfg, true)
}

fn read_inner(
    text: &str,
    cwd: Option<&str>,
    environ: &BTreeMap<String, String>,
    cfg: ShellReadConfig,
    local_routes: bool,
) -> Result<Read, OverCap> {
    let mut out = Read {
        cap: cfg.max_bytes,
        cds: Some(Vec::new()),
        dirs_on_disk: cfg.dirs_on_disk,
        cd_searches: environ.get("CDPATH").is_some_and(|v| !v.is_empty()),
        ..Read::default()
    };
    let mut reader = Reader::new(
        chars_exact(text),
        &mut out,
        environ,
        "top",
        0,
        cwd.map(str::to_string),
        cfg.max_depth,
        cfg.max_paren_frames,
        None,
    );
    reader.local_routes = local_routes;
    let got = reader.statements().and_then(|()| {
        if local_routes {
            Ok(())
        } else {
            docs_settle(&mut out, cfg.max_depth, cfg.max_paren_frames)
        }
    });
    // A reading that stopped short closed no loop: what its commands' folders may be is not settled.
    let stopped = got.is_err();
    out.cwd_opaque |= stopped;
    match got {
        Ok(()) => {}
        // The earliest reason is the true cause: a stop at the end never overwrites one the reading met first.
        Err(Stop::Unfinished(what, line, col)) => {
            if out.unread.is_none() {
                out.unread = Some(what.to_string());
                out.unread_line = Some(line);
                out.unread_col = Some(col);
            }
        }
        Err(Stop::Recursion) => set_once(&mut out.unread, "RecursionError"),
        Err(Stop::Cap) => {
            return Err(OverCap {
                cap: cfg.max_bytes,
                counted: out.floor,
            })
        }
    }
    // What moves the whole call's folder (pushd, source, env -C), or a cd in a form [`folders`] does not follow.
    let lost = out.cwd_unsettled || (out.cwd_opaque && out.cwd_change);
    out.cwd_unsettled |= out.cwd_control && out.cwd_change;
    // A function, an eval or a sourced file may set any variable.
    let vars = if out.cwd_opaque || out.moved_unseen { BTreeMap::new() } else { std::mem::take(&mut out.made_vars) };
    let made = |w: &str| w.trim_start_matches(['$', '{']).split(|c| !ascii_name(c)).next().and_then(|name| vars.get(name)) == Some(&true);
    for command in &mut out.commands {
        // One such form leaves the commands from it on unknown, not those that ran before it.
        command.made_dirs.retain(|(w, ..)| made(w));
        let lost = lost && (stopped || !command.before_opaque);
        if lost || command.cwds.as_ref().is_some_and(|cwds| cwds.contains(&None)) {
            command.cwds = Some(Vec::new());
        } else {
            command.cwd_unknown_cd = None;
            command.cwd_unknown_may_stay = false;
        }
        if lost {
            command.cwd_reached.clear();
            command.cwd_need.clear();
        }
    }
    let mut scripts = Vec::new();
    for command in &out.commands {
        if INTERPRETERS.contains(&command.program()) {
            let args = command.args();
            for (k, w) in args.iter().enumerate() {
                if (w.text == "-c" || w.text == "-e") && k + 1 < args.len() {
                    scripts.push((command.program().to_string(), args[k + 1].text.clone()));
                    break;
                }
            }
        }
    }
    out.scripts.extend(scripts);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_opening_finds_a_command_where_it_starts_and_never_inside_quotes_or_substitutions() {
        fn at(c: &str) -> Option<Vec<&str>> {
            super::spans_opening(c, &["git", "grep"]).map(|v| v.iter().map(|(s, e)| &c[*s..*e]).collect())
        }
        assert_eq!(at("git grep -n x"), Some(vec!["git grep"]));
        assert_eq!(at("cd /r && git  grep -n x | head; (git grep -l y)"), Some(vec!["git  grep", "git grep"]));
        assert_eq!(at("echo 'git grep -n x' \"git grep\""), Some(vec![]));
        assert_eq!(at("git grepx; mygit grep; git grep"), Some(vec!["git grep"]));
        assert_eq!(at("x=$(git grep -n x)"), None);
        assert_eq!(at("echo `git grep -n x`"), None);
        assert_eq!(at("cat <<EOF\ngit grep -n x\nEOF"), None);
        assert_eq!(at("echo hi # git grep -n x"), None);
        assert_eq!(at("echo 'open"), None);
    }

    /// `loop_bodies`: each loop's per-iteration commands, so a rule can tell a command run once per item from one run once.
    #[test]
    fn loop_bodies_name_the_commands_each_time_round_runs() {
        let env = BTreeMap::new();
        let programs = |r: &Read, a: usize, b: usize| -> Vec<String> {
            r.commands[a..b].iter().map(|c| c.program().to_string()).collect()
        };
        // A while loop over a pipe: the producer runs once; the condition's read and the body run each time round.
        let r = read("git rev-list --all | while read sha; do git merge-base --is-ancestor \"$sha\" main && echo \"$sha\"; done | wc -l", None, &env, 8);
        assert_eq!(r.loop_bodies.len(), 1, "{:#}", r.to_json_within(usize::MAX).unwrap());
        let body = &r.loop_bodies[0];
        assert_eq!((body.kind, body.items.is_none()), ("while", true));
        assert_eq!(programs(&r, body.first, body.end), ["read", "git", "echo"], "{:#}", r.to_json_within(usize::MAX).unwrap());
        assert_eq!(r.commands[0].program(), "git");
        assert_eq!(r.commands[r.commands.len() - 1].program(), "wc");
        // A for over a substitution: its producer is read with the head; the body, and a substitution in it, per item.
        let r = read("for f in $(git ls-files); do x=$(python3 -c 'print(1)' \"$f\"); echo \"$x\"; done", None, &env, 8);
        let body = &r.loop_bodies[0];
        assert_eq!(body.kind, "for");
        let items = body.items.as_ref().expect("a for list");
        assert!(items.len() == 1 && items[0].dynamic, "{:#}", r.to_json_within(usize::MAX).unwrap());
        assert_eq!(programs(&r, body.first, body.end), ["python3", "echo"], "{:#}", r.to_json_within(usize::MAX).unwrap());
        // A literal list, a nested loop and the redirect after done.
        let r = read("for r in a b c\ndo\n  until git -C \"$r\" fetch; do sleep 5; done\ndone < /dev/null", None, &env, 8);
        assert_eq!(r.loop_bodies.len(), 2, "{:#}", r.to_json_within(usize::MAX).unwrap());
        let (inner, outer) = (&r.loop_bodies[0], &r.loop_bodies[1]);
        assert_eq!((inner.kind, outer.kind), ("until", "for"));
        assert_eq!(outer.items.as_ref().map(|w| w.iter().map(|w| w.text.as_str()).collect::<Vec<_>>()), Some(vec!["a", "b", "c"]));
        assert_eq!(programs(&r, inner.first, inner.end), ["git", "sleep"]);
        assert_eq!(programs(&r, outer.first, outer.end), ["git", "sleep"]);
        // An xargs that starts its command once per item is a loop over it; a plain xargs packs many items a run.
        let r = read("git ls-files | xargs -0n1 git log -1 --format=%ci", None, &env, 8);
        assert_eq!(r.loop_bodies.len(), 1, "{:#}", r.to_json_within(usize::MAX).unwrap());
        assert_eq!((r.loop_bodies[0].kind, r.loop_bodies[0].first, r.loop_bodies[0].end), ("xargs", 1, 2));
        assert_eq!(r.commands[1].program(), "git");
        for text in ["git ls-files | xargs grep -l x", "ls | xargs -n 50 wc -l", "ls | xargs -P4 -n100 gzip"] {
            assert!(read(text, None, &env, 8).loop_bodies.is_empty(), "{text}");
        }
        for text in ["ls | xargs -I{} cp {} /tmp", "ls | xargs --max-args=1 rm", "ls | xargs -L 1 cat", "ls | xargs -i echo {}"] {
            assert_eq!(read(text, None, &env, 8).loop_bodies.len(), 1, "{text}");
        }
        // Loop words as arguments open nothing.
        let r = read("echo while do done for", None, &env, 8);
        assert!(r.loop_bodies.is_empty(), "{:#}", r.to_json_within(usize::MAX).unwrap());
    }

    #[test]
    fn budget_bounds_reading() {
        let env = BTreeMap::new();
        let big = "a ".repeat(1 << 16);
        let cfg = ShellReadConfig {
            max_depth: 4,
            max_bytes: 1024,
            max_paren_frames: 990,
            ..ShellReadConfig::default()
        };
        let err = read_with_config(&big, None, &env, cfg).expect_err("must stop past cap");
        assert!(err.counted > 1024);
    }

    #[test]
    fn unread_line_tracks_opening_line_across_multiline_and_nested_commands() {
        let env = BTreeMap::new();
        let r = read("cd /tmp\necho ok\ngit push origin 'unterminated\nline 4", None, &env, 8);
        assert_eq!(r.unread.as_deref(), Some("quote"));
        assert_eq!(r.unread_line, Some(3));
        assert_eq!(r.unread_col, Some(17));
        assert_eq!(r.to_json_with_loops_within(usize::MAX).unwrap()["unread_line"], 3);
        assert_eq!(r.to_json_with_loops_within(usize::MAX).unwrap()["unread_col"], 17);
        assert!(r.to_json_within(usize::MAX).unwrap().get("unread_line").is_none(), "prior parity JSON keeps exact schema");
        assert!(r.to_json_within(usize::MAX).unwrap().get("unread_col").is_none(), "prior parity JSON keeps exact schema");

        let r2 = read("cd /tmp\necho \"open on line 2\nstill open\nline 4", None, &env, 8);
        assert_eq!(r2.unread.as_deref(), Some("quote"));
        assert_eq!(r2.unread_line, Some(2));
        assert_eq!(r2.unread_col, Some(6));

        let r3 = read("cd /tmp\nfab task comment task/1 --stdin <<'EOF'\nbody line 3", None, &env, 8);
        assert_eq!(r3.unread.as_deref(), Some("heredoc"));
        assert_eq!(r3.unread_line, Some(2));
        // A heredoc's place is the newline that ends the opener line, where the body was owed: no sign stands there,
        // so only the line is what this row's wording reads.
        assert!(r3.unread_col.is_some());

        let r4 = read("cd /tmp\nbash <<'EOF'\necho ok\ngit push 'unterminated\nEOF", None, &env, 8);
        assert_eq!(r4.unread.as_deref(), Some("quote"));
        assert_eq!(r4.unread_line, Some(4));
        assert_eq!(r4.unread_col, Some(10));
    }

}
