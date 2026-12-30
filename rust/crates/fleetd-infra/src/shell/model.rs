//! Data model, path helpers, Unicode digit table, wrapper table, and SSH argument helpers for
//! `fleetd_infra::shell`.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

/// Python `str.isspace()` (Unicode whitespace plus the C0 separators U+001C..U+001F; U+0085 is
/// already White_Space). The one copy every `py_space`/`is_py_space` twin delegates to.
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Trailing path component after the last `/`.
pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// Configurable bounds for shell command parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShellReadConfig {
    pub max_depth: usize,
    pub max_bytes: usize,
    pub max_paren_frames: usize,
    /// A cd to a folder that is there is taken to have moved the shell: only one that is not there can fail
    /// ([`Command::cwds`]). It reads the disk; off, whichever cd may have failed counts.
    pub dirs_on_disk: bool,
}

impl Default for ShellReadConfig {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_bytes: 1 << 20,
            max_paren_frames: 990,
            dirs_on_disk: false,
        }
    }
}

pub(super) const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "fi", "do", "done", "while", "until", "case", "esac", "function",
    "time", "!", "{", "}", "coproc",
];
pub(super) const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];
/// A shell's long options that take the next word as their value (`bash --rcfile FILE`).
pub(super) const SHELL_VALUED_LONG: &[&str] = &["--rcfile", "--init-file"];
pub(super) const INTERPRETERS: &[&str] = &[
    "python",
    "python3",
    "python3.12",
    "python3.13",
    "python3.14",
    "perl",
    "ruby",
    "node",
];
const SSH_VALUED: &str = "bcDEeFIiJLlmOopQRSWw";
/// Programs whose standard input is data, never code: file and stream transformers whose literal words pick files, options or sets — none executes a word, and none prints its arguments to standard output, so nothing piped through them becomes commands.
const DATA_PROGRAMS: &[&str] = &[
    "base32", "base64", "b2sum", "bunzip2", "bzcat", "bzip2", "cat", "cksum", "colrm", "column",
    "comm", "cmp", "cut", "dd", "diff", "egrep", "expand", "fgrep", "fmt", "fold", "grep",
    "gunzip", "gzip", "hexdump", "iconv", "join", "lz4", "md5sum", "nl", "numfmt", "od",
    "patch", "paste", "pr", "rev", "rg", "sha1sum", "sha224sum", "sha256sum", "sha384sum",
    "sha512sum", "sort", "sponge", "strings", "sum", "tac", "tail", "tee", "tr", "unexpand",
    "uniq", "unxz", "wc", "xxd", "xz", "xzcat", "zcat", "zstd",
];
/// The redirect operators a rule reads a command's target as a write for (`file_write`'s
/// `WRITE_OPS`, `actions`' write targets): a here-document body behind one is the file's
/// content, which rules judge, so the body never narrows.
const WRITE_REDIRECT_OPS: &[&str] = &[">", ">>", ">|", "<>", ">&"];
/// The absolute directories a [`DATA_PROGRAMS`] name may be invoked by and still count as the
/// known program: `cat` bare (PATH-resolved) or `/bin/cat`, never `./cat`, `/tmp/cat` or
/// `/opt/cat` — a path the reader cannot vouch for is unknown, not data.
const SYSTEM_BIN_PREFIXES: &[&str] = &[
    "/bin/", "/sbin/", "/usr/bin/", "/usr/sbin/", "/usr/local/bin/", "/usr/local/sbin/",
];
/// The first-line bound of a narrowed data here-document in `shell.parse`'s JSON: a single-line 100 KB body would otherwise go over whole.
const NARROWED_FIRST_LINE: usize = 200;

/// `shell_parse.data_literal_bytes`' shipped default: the byte size past which `shell.parse`'s JSON
/// hands a data here-document over as its length and first line. Under it every
/// answer is whole, so ordinary heredocs read exactly as before.
pub const DATA_LITERAL_BYTES_DEFAULT: usize = 32 << 10;

/// `text` whole under `cap` bytes, else `"<N bytes> first line"` — the shape `shell.parse`'s JSON gives a
/// here-document body past `shell_parse.data_literal_bytes`.
fn narrowed_literal(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let first: String = text
        .split('\n')
        .next()
        .unwrap_or("")
        .chars()
        .take(NARROWED_FIRST_LINE)
        .collect();
    format!("<{} bytes> {}", text.len(), first)
}

/// Whether command `from`'s standard output can reach a pipeline consumer that is not a [`DATA_PROGRAMS`] member —
/// walking `consumer_of` (a producer's index to the command reading its pipe) to the pipeline's end. Consumer
/// indices only grow along the walk, so it ends. True keeps a here-document body whole: `cat <<'EOF' | bash` hands
/// the body to bash as code though cat is a data program, and `cat <<'EOF' | grep x | bash` reaches it through
/// grep.
fn output_reaches_nondata(consumer_of: &[Option<usize>], commands: &[Command], from: usize) -> bool {
    let mut at = from;
    while let Some(next) = consumer_of.get(at).copied().flatten() {
        if !commands[next].data_program() {
            return true;
        }
        at = next;
    }
    false
}

pub(super) struct Wrapper {
    pub value: &'static [&'static str],
    pub count: usize,
    pub assigns: bool,
}

pub(super) fn wrapper(name: &str) -> Option<Wrapper> {
    let w = |value, count, assigns| Some(Wrapper { value, count, assigns });
    match name {
        "env" => w(&["-u", "--unset", "-C", "--chdir", "-S", "--split-string"], 0, true),
        "nice" => w(&["-n", "--adjustment"], 0, false),
        "ionice" => w(&["-c", "--class", "-n", "--classdata", "-p", "-P", "-u"], 0, false),
        "nohup" | "command" | "builtin" | "setsid" => w(&[], 0, false),
        "exec" => w(&["-a"], 0, false),
        "time" => w(&["-f", "-o"], 0, false),
        // sudo(8): every option that takes a value, short and long (`-D /tmp git push` runs git, not /tmp).
        "sudo" => w(
            &[
                "-u", "--user", "-g", "--group", "-h", "--host", "-p", "--prompt", "-C", "--close-from", "-D",
                "--chdir", "-R", "--chroot", "-T", "--command-timeout", "-r", "--role", "-t", "--type", "-U",
                "--other-user",
            ],
            0,
            true,
        ),
        "doas" => w(&["-u", "-C"], 0, false),
        "stdbuf" => w(&["-i", "-o", "-e"], 0, false),
        "timeout" => w(&["-k", "--kill-after", "-s", "--signal"], 1, false),
        "chrt" => w(&["-T", "-P", "-D"], 1, false),
        "taskset" => w(&[], 1, false),
        "xargs" => w(
            &[
                "-n",
                "--max-args",
                "-P",
                "--max-procs",
                "-I",
                "-L",
                "--max-lines",
                "-d",
                "--delimiter",
                "-a",
                "--arg-file",
                "-s",
                "--max-chars",
                "-E",
                "--eof",
            ],
            0,
            false,
        ),
        "fleet-keep" => w(&["--for", "--name", "--unit"], 0, false),
        concat!("fl", "ock") => w(&["-w", "--timeout", "-E", "--conflict-exit-code"], 1, false),
        _ => None,
    }
}

/// Whether a wrapper option word `t` takes the next word as its value: an exact valued option (`-u`, `--user`)
/// or a short-option cluster whose first valued short option is its last character (`-nu`, `-nD`, `-iC`).
/// A valued short option followed by more characters (`-D/tmp`, `-nD/tmp`, `-uS`) carries its value inline.
pub(super) fn wrapper_takes_next(spec: &Wrapper, t: &str) -> bool {
    if spec.value.contains(&t) {
        return true;
    }
    if !t.starts_with('-') || t.starts_with("--") || t.len() <= 2 {
        return false;
    }
    let mut chars = t[1..].chars().peekable();
    while let Some(ch) = chars.next() {
        let is_valued = spec.value.iter().any(|opt| {
            let mut cs = opt.chars();
            cs.next() == Some('-') && cs.next() == Some(ch) && cs.next().is_none()
        });
        if is_valued {
            return chars.peek().is_none();
        }
    }
    false
}

/// The trailing text after short option `flag` in option word `t`, when `t` invokes `flag` (not as part of an
/// earlier valued short option's attached operand, e.g. `-uS` invokes `-u` with operand `S`, not `-S`).
pub(super) fn wrapper_short_opt<'a>(spec: &Wrapper, t: &'a str, flag: char) -> Option<&'a str> {
    if !t.starts_with('-') || t.starts_with("--") || t.len() < 2 {
        return None;
    }
    let body = &t[1..];
    for (idx, ch) in body.char_indices() {
        if ch == flag {
            return Some(&body[idx + ch.len_utf8()..]);
        }
        let is_valued = spec.value.iter().any(|opt| {
            let mut cs = opt.chars();
            cs.next() == Some('-') && cs.next() == Some(ch) && cs.next().is_none()
        });
        if is_valued {
            return None;
        }
    }
    None
}

/// How many following words a shell option word takes as its values: `1` for a valued long option
/// (`bash --rcfile FILE`), or the number of `o`/`O` flags in a short-option cluster (`-o pipefail` -> 1,
/// `-oc pipefail` -> 1, `-oO pipefail extglob` -> 2).
pub(super) fn shell_valued_count(t: &str) -> usize {
    if t.starts_with("--") {
        usize::from(SHELL_VALUED_LONG.contains(&t))
    } else if t.len() >= 2 && t.starts_with(['-', '+']) {
        t[1..].bytes().filter(|&b| b == b'o' || b == b'O').count()
    } else {
        0
    }
}

/// Whether a shell run with these arguments reads its standard input as its script: no `-c`, and either `-s` set or no script operand.
pub(super) fn shell_reads_stdin(args: &[Word]) -> bool {
    if args.iter().all(|w| w.text.starts_with('-')) {
        return true;
    }
    let (mut stdin, mut k) = (false, 0);
    while let Some(w) = args.get(k) {
        let t = w.text.as_str();
        if w.dynamic {
            return true;
        }
        if t == "--" || t == "-" {
            return stdin || k + 1 >= args.len();
        }
        if t.len() < 2 || !t.starts_with(['-', '+']) {
            return stdin;
        }
        if !t.starts_with("--") {
            if t.starts_with('-') && t.contains('c') {
                return false;
            }
            if t.contains('s') {
                stdin = t.starts_with('-');
            }
        }
        k += 1 + shell_valued_count(t);
    }
    true
}

/// The word a shell or `source` (`.`) runs as its script file: the first past the options (`bash -x FILE`,
/// `source -p PATH FILE`), or None when `-c` or `-s` makes the words something else. A dynamic word may be an option
/// or the operand: it is returned as it is.
pub(super) fn script_operand<'w>(program: &str, args: &'w [Word]) -> Option<&'w Word> {
    let shell = SHELLS.contains(&program);
    let (mut stdin, mut k) = (false, 0);
    while let Some(w) = args.get(k) {
        let t = w.text.as_str();
        if !w.dynamic && (t == "--" || (shell && t == "-")) {
            k += 1;
            break;
        }
        if w.dynamic || t.len() < 2 || !t.starts_with(['-', '+']) {
            break;
        }
        if !shell {
            k += 1 + usize::from(t == "-p");
            continue;
        }
        if !t.starts_with("--") {
            if t.starts_with('-') && t.contains('c') {
                return None;
            }
            if t.contains('s') {
                stdin = t.starts_with('-');
            }
        }
        k += 1 + shell_valued_count(t);
    }
    if stdin {
        None
    } else {
        args.get(k)
    }
}

/// Decode an ANSI-C quoted string (`$'...'`) whose body starts at `from` (just past the opening quote):
/// the decoded text and the index just past the closing quote, or None when it never closes.
pub(super) fn ansi_c(s: &[char], from: usize) -> Option<(String, usize)> {
    let digits = |at: usize, max: usize, radix: u32| -> (u32, usize) {
        let (mut value, mut n) = (0u32, 0usize);
        while n < max {
            match s.get(at + n).and_then(|c| c.to_digit(radix)) {
                Some(d) => {
                    value = value.saturating_mul(radix).saturating_add(d);
                    n += 1;
                }
                None => break,
            }
        }
        (value, n)
    };
    let mut out = String::new();
    let mut i = from;
    loop {
        let c = *s.get(i)?;
        if c == '\'' {
            return Some((out, i + 1));
        }
        if c != '\\' {
            out.push(c);
            i += 1;
            continue;
        }
        let e = *s.get(i + 1)?;
        i += 2;
        let simple = match e {
            'a' => Some('\u{7}'),
            'b' => Some('\u{8}'),
            'e' | 'E' => Some('\u{1b}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\u{b}'),
            '\\' | '\'' | '"' | '?' => Some(e),
            _ => None,
        };
        if let Some(ch) = simple {
            out.push(ch);
            continue;
        }
        let (value, used) = match e {
            '0'..='7' => {
                let (v, n) = digits(i - 1, 3, 8);
                (Some(v & 0xff), n.saturating_sub(1))
            }
            'x' => match digits(i, 2, 16) {
                (_, 0) => (None, 0),
                (v, n) => (Some(v), n),
            },
            'u' => match digits(i, 4, 16) {
                (_, 0) => (None, 0),
                (v, n) => (Some(v), n),
            },
            'U' => match digits(i, 8, 16) {
                (_, 0) => (None, 0),
                (v, n) => (Some(v), n),
            },
            'c' => match s.get(i) {
                Some(&x) => (Some((x as u32) & 0x1f), 1),
                None => (None, 0),
            },
            _ => (None, 0),
        };
        match value.and_then(char::from_u32) {
            Some('\0') => {
                // Bash truncates `$'...'` at the first NUL byte (`$'git\x00xxx'` runs `git`).
                // Still consume through the real closing `'` (skipping escaped `\'` / `\\`).
                i += used;
                loop {
                    let ch = *s.get(i)?;
                    if ch == '\'' {
                        return Some((out, i + 1));
                    }
                    if ch == '\\' {
                        let _ = *s.get(i + 1)?;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            Some(ch) => {
                out.push(ch);
                i += used;
            }
            None => {
                out.push('\\');
                out.push(e);
            }
        }
    }
}

/// GNU `env -S`'s split of its string into arguments: whitespace separates, quotes group, the backslash escapes
/// `env` documents decode, and `#` at a word's start begins a comment. The bool is false when the string holds
/// what this cannot resolve exactly here (`${VAR}`, `\c`, an unknown escape): those words read dynamic.
pub(super) fn env_split(text: &str, dynamic: bool) -> (Vec<Word>, bool) {
    let s: Vec<char> = text.chars().collect();
    let (mut words, mut exact) = (Vec::new(), !dynamic);
    let (mut cur, mut have, mut odd) = (String::new(), false, dynamic);
    let flush = |cur: &mut String, have: &mut bool, odd: &mut bool, words: &mut Vec<Word>| {
        if *have {
            words.push(Word::plain(std::mem::take(cur), *odd, false));
        }
        *have = false;
        *odd = dynamic;
    };
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < s.len() {
        let c = s[i];
        match (quote, c) {
            (None, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}') => {
                flush(&mut cur, &mut have, &mut odd, &mut words);
                i += 1;
            }
            (None, '#') if !have => break,
            (None, '\'' | '"') => {
                quote = Some(c);
                have = true;
                i += 1;
            }
            (Some(q), _) if c == q => {
                quote = None;
                i += 1;
            }
            (Some('\''), _) => {
                cur.push(c);
                i += 1;
            }
            (_, '$') => {
                exact = false;
                odd = true;
                have = true;
                cur.push(c);
                i += 1;
            }
            (_, '\\') => {
                let e = s.get(i + 1).copied();
                i += 2;
                match e {
                    Some('_') if quote.is_none() => flush(&mut cur, &mut have, &mut odd, &mut words),
                    Some('_') => cur.push(' '),
                    Some('n') => cur.push('\n'),
                    Some('t') => cur.push('\t'),
                    Some('r') => cur.push('\r'),
                    Some('f') => cur.push('\u{c}'),
                    Some('v') => cur.push('\u{b}'),
                    Some(e @ ('\\' | '\'' | '"' | '#' | '$')) => cur.push(e),
                    other => {
                        exact = false;
                        odd = true;
                        cur.push('\\');
                        if let Some(o) = other {
                            cur.push(o);
                        }
                    }
                }
                if e != Some('_') || quote.is_some() {
                    have = true;
                }
            }
            _ => {
                cur.push(c);
                have = true;
                i += 1;
            }
        }
    }
    if quote.is_some() {
        exact = false;
        odd = true;
    }
    flush(&mut cur, &mut have, &mut odd, &mut words);
    (words, exact)
}

/// Python's `str.isdigit()` Unicode ranges (Numeric_Type Digit or Decimal).
const DIGITS: &[(u32, u32)] = &[
    (0x30, 0x39), (0xB2, 0xB3), (0xB9, 0xB9), (0x660, 0x669), (0x6F0, 0x6F9), (0x7C0, 0x7C9),
    (0x966, 0x96F), (0x9E6, 0x9EF), (0xA66, 0xA6F), (0xAE6, 0xAEF), (0xB66, 0xB6F), (0xBE6, 0xBEF),
    (0xC66, 0xC6F), (0xCE6, 0xCEF), (0xD66, 0xD6F), (0xDE6, 0xDEF), (0xE50, 0xE59), (0xED0, 0xED9),
    (0xF20, 0xF29), (0x1040, 0x1049), (0x1090, 0x1099), (0x1369, 0x1371), (0x17E0, 0x17E9),
    (0x1810, 0x1819), (0x1946, 0x194F), (0x19D0, 0x19DA), (0x1A80, 0x1A89), (0x1A90, 0x1A99),
    (0x1B50, 0x1B59), (0x1BB0, 0x1BB9), (0x1C40, 0x1C49), (0x1C50, 0x1C59), (0x2070, 0x2070),
    (0x2074, 0x2079), (0x2080, 0x2089), (0x2460, 0x2468), (0x2474, 0x247C), (0x2488, 0x2490),
    (0x24EA, 0x24EA), (0x24F5, 0x24FD), (0x24FF, 0x24FF), (0x2776, 0x277E), (0x2780, 0x2788),
    (0x278A, 0x2792), (0xA620, 0xA629), (0xA8D0, 0xA8D9), (0xA900, 0xA909), (0xA9D0, 0xA9D9),
    (0xA9F0, 0xA9F9), (0xAA50, 0xAA59), (0xABF0, 0xABF9), (0xFF10, 0xFF19), (0x104A0, 0x104A9),
    (0x10A40, 0x10A43), (0x10D30, 0x10D39), (0x10D40, 0x10D49), (0x10E60, 0x10E68),
    (0x11052, 0x1105A), (0x11066, 0x1106F), (0x110F0, 0x110F9), (0x11136, 0x1113F),
    (0x111D0, 0x111D9), (0x112F0, 0x112F9), (0x11450, 0x11459), (0x114D0, 0x114D9),
    (0x11650, 0x11659), (0x116C0, 0x116C9), (0x116D0, 0x116E3), (0x11730, 0x11739),
    (0x118E0, 0x118E9), (0x11950, 0x11959), (0x11BF0, 0x11BF9), (0x11C50, 0x11C59),
    (0x11D50, 0x11D59), (0x11DA0, 0x11DA9), (0x11F50, 0x11F59), (0x16130, 0x16139),
    (0x16A60, 0x16A69), (0x16AC0, 0x16AC9), (0x16B50, 0x16B59), (0x16D70, 0x16D79),
    (0x1CCF0, 0x1CCF9), (0x1D7CE, 0x1D7FF), (0x1E140, 0x1E149), (0x1E2F0, 0x1E2F9),
    (0x1E4F0, 0x1E4F9), (0x1E5F1, 0x1E5FA), (0x1E950, 0x1E959), (0x1F100, 0x1F10A),
    (0x1FBF0, 0x1FBF9),
];

pub(super) fn py_isdigit_char(c: char) -> bool {
    let c = c as u32;
    DIGITS
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Python `str.isdigit()` for command arguments, including non-decimal digits.
pub fn py_isdigit(text: &str) -> bool {
    !text.is_empty() && text.chars().all(py_isdigit_char)
}

pub(super) fn ascii_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

pub(super) fn ascii_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

pub(super) fn assign_match(text: &str) -> Option<(String, usize)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || !ascii_name_start(chars[0]) {
        return None;
    }
    let mut i = 1;
    while i < chars.len() && ascii_name(chars[i]) {
        i += 1;
    }
    let name: String = chars[..i].iter().collect();
    if i < chars.len() && chars[i] == '+' {
        i += 1;
    }
    if i < chars.len() && chars[i] == '=' {
        Some((name, i + 1))
    } else {
        None
    }
}

pub(super) fn after(text: &str, chars: usize) -> String {
    text.chars().skip(chars).collect()
}

pub(super) fn any_expansion_at(s: &[char], i: usize) -> bool {
    match s.get(i) {
        Some('`') => true,
        Some('$') => {
            let mut k = i + 1;
            while starts(s, k, "\\\n") {
                k += 2;
            }
            s.get(k)
                .is_some_and(|&c| c.is_ascii_alphanumeric() || "_{(@*#?!$-".contains(c))
        }
        _ => false,
    }
}

pub(super) fn starts(s: &[char], at: usize, pat: &str) -> bool {
    for (i, c) in (at..).zip(pat.chars()) {
        if s.get(i) != Some(&c) {
            return false;
        }
    }
    true
}

pub(super) fn find(s: &[char], pat: &str, from: usize) -> Option<usize> {
    let first = pat.chars().next()?;
    let mut i = from;
    while i < s.len() {
        if s[i] == first && starts(s, i, pat) {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub(super) fn slice(s: &[char], a: usize, b: usize) -> String {
    let b = b.min(s.len());
    if a >= b {
        return String::new();
    }
    s[a..b].iter().collect()
}

pub(super) fn one_of(c: char, set: &str) -> bool {
    set.contains(c)
}

pub(super) fn quoted_splits(s: &[char], at: usize) -> bool {
    if starts(s, at, "$@") {
        return true;
    }
    if !starts(s, at, "${") {
        return false;
    }
    let end = find(s, "}", at + 2).unwrap_or(s.len());
    let body: Vec<char> = s[(at + 2).min(end)..end].to_vec();
    let text: String = body.iter().collect();
    if text.starts_with('@') || text.contains("[@]") || text.contains("$@") {
        return true;
    }
    (0..body.len()).any(|p| {
        if body[p] != '!' || !(p == 0 || p >= 2 && body[p - 2] == '$' && body[p - 1] == '{') {
            return false;
        }
        let mut q = p + 1;
        if q >= body.len() || !ascii_name_start(body[q]) {
            return false;
        }
        q += 1;
        while q < body.len() && ascii_name(body[q]) {
            q += 1;
        }
        q < body.len() && body[q] == '@'
    })
}

/// `posixpath.normpath`.
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".." || (initial == 0 && comps.is_empty()) || comps.last() == Some(&"..") {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = format!("{}{}", "/".repeat(initial), comps.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `posixpath.join(a, b)` for two parts.
pub(crate) fn join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        b.to_string()
    } else if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// One shell word, with quotes removed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Word {
    pub text: String,
    pub dynamic: bool,
    pub glob: bool,
    pub literal_prefix: Option<String>,
    pub split: bool,
    /// The word holds a process substitution (`<(cmd)`, `/<(cmd)`): bash makes it a path to cmd's output, whose text
    /// this reader does not know. Not part of the JSON reading.
    pub subst: bool,
}

impl Word {
    pub(super) fn plain(text: String, dynamic: bool, glob: bool) -> Self {
        Self {
            text,
            dynamic,
            glob,
            ..Self::default()
        }
    }

    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("text".into(), Value::String(self.text.clone()));
        map.insert("dynamic".into(), Value::Bool(self.dynamic));
        map.insert("glob".into(), Value::Bool(self.glob));
        map.insert(
            "literal_prefix".into(),
            self.literal_prefix
                .as_deref()
                .map_or(Value::Null, |s| Value::String(s.to_string())),
        );
        map.insert("split".into(), Value::Bool(self.split));
        Value::Object(map)
    }
}

/// One simple command, past its assignments and wrappers.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub words: Vec<Word>,
    pub assigns: Assigns,
    pub redirects: Vec<(String, Word)>,
    pub cwd: Option<String>,
    pub cwd_unsettled: bool,
    pub origin: &'static str,
    pub host: Option<String>,
    pub wrapped: Vec<String>,
    pub stdin_body: Option<(String, bool)>,
    pub(super) stdin_body_line: Option<usize>,
    pub piped_from: Option<usize>,
    pub cwds: Option<Vec<Option<String>>>,
    /// Where more than one of `cwds` is left: the folder it runs in when every cd before it ran, then every other folder a
    /// cd before it names. Empty when that is not one folder.
    pub cwd_reached: Vec<String>,
    /// Disk directories that must exist for `cwd_reached` to hold (hosted-rule `shell.parse`; empty when `cwd_reached` itself is checked).
    /// Populated when a `cd` targeted a `mktemp -d` folder whose parent must exist on disk before the script runs.
    pub cwd_need: Vec<String>,
    /// The `cd` target spelling (e.g. `"$d"`) that made `cwds` empty/unknown (hosted-rule `shell.parse`).
    pub cwd_unknown_cd: Option<String>,
    /// True when `cwd_unknown_cd` came from a `cd` without `&&` or `set -e` so a failed `cd` may leave the command in the
    /// starting folder (hosted-rule `shell.parse`).
    pub cwd_unknown_may_stay: bool,
    /// The arguments of a `git` that spell a folder the text made itself (`"$d"` after `d=$(mktemp -d /named/x.XXXXXX)`, set
    /// once and surely): the spelling, the folder, and the one that must be there for `mktemp` to have made it.
    pub made_dirs: Vec<(String, String, String)>,
    /// Internal: whether descriptor 1 was redirected on this command.
    pub(super) stdout_redirected: bool,
    /// Internal: read at the text's own level, outside every loop and branch, before anything the reader does not follow:
    /// what comes later in the text cannot move the shell this command already ran in.
    pub(super) before_opaque: bool,
}

impl Command {
    pub(super) fn new(
        words: Vec<Word>,
        assigns: Assigns,
        redirects: Vec<(String, Word)>,
        cwd: Option<String>,
        origin: &'static str,
        host: Option<String>,
    ) -> Self {
        Self {
            words,
            assigns,
            redirects,
            cwd,
            cwd_unsettled: false,
            origin,
            host,
            wrapped: Vec::new(),
            stdin_body: None,
            stdin_body_line: None,
            piped_from: None,
            cwds: None,
            cwd_reached: Vec::new(),
            cwd_need: Vec::new(),
            cwd_unknown_cd: None,
            cwd_unknown_may_stay: false,
            made_dirs: Vec::new(),
            stdout_redirected: false,
            before_opaque: false,
        }
    }

    pub fn program(&self) -> &str {
        match self.words.first() {
            Some(w) if !w.dynamic => basename(&w.text),
            _ => "",
        }
    }

    pub fn args(&self) -> &[Word] {
        self.words.get(1..).unwrap_or(&[])
    }

    /// Whether the command's program is POSITIVELY known to treat its standard input as data: a non-dynamic first word
    /// that is a bare [`DATA_PROGRAMS`] name or that name under a [`SYSTEM_BIN_PREFIXES`] directory. `program()`'s
    /// empty name — no words, or a dynamic first word like `$SHELL` or `$(which bash)` — is unknown, not data, and
    /// anything not listed stays whole: a shell, an interpreter, `ssh`, `eval`, a program that reads commands from
    /// stdin, a wrapper that runs its arguments, or a name this list does not know. Gates only the here-document body
    /// narrowing — words never narrow regardless.
    fn data_program(&self) -> bool {
        let Some(w) = self.words.first() else { return false };
        if w.dynamic {
            return false;
        }
        let name = basename(&w.text);
        DATA_PROGRAMS.contains(&name)
            && (w.text == name
                || SYSTEM_BIN_PREFIXES
                    .iter()
                    .any(|prefix| w.text.strip_prefix(prefix) == Some(name)))
    }

    /// Whether this command's quoted here-document body may narrow: only a bare stdin-to-stdout transform — no
    /// arguments (the act-text rungs match a command's argv before reading its `stdin_body`, and argv carries the
    /// arguments) and no write redirect (`file_write` reads the body as the file's content for its staging-dump and
    /// instruction-bloat checks).
    fn stdin_narrowable(&self) -> bool {
        self.data_program()
            && self.args().is_empty()
            && !self
                .redirects
                .iter()
                .any(|(op, _)| WRITE_REDIRECT_OPS.contains(&op.as_str()))
    }

    pub fn to_json(&self) -> Value {
        self.command_json(true)
    }

    fn command_json(&self, include_args: bool) -> Value {
        self.command_json_data(include_args, None)
    }

    /// [`Command::command_json`], with `stdin_data` the byte size past which a quoted here-document body goes over as its length and first line ([`narrowed_literal`]) where the body cannot reach a non-data consumer downstream.
    fn command_json_data(&self, include_args: bool, stdin_data: Option<usize>) -> Value {
        let stdin_data = stdin_data.filter(|_| self.stdin_narrowable());
        let words = |ws: &[Word]| Value::Array(ws.iter().map(|w| w.to_json()).collect());
        let pair = |(a, w): &(String, Word)| {
            Value::Array(vec![Value::String(a.clone()), w.to_json()])
        };
        let text = |t: &Option<String>| {
            t.as_deref()
                .map_or(Value::Null, |s| Value::String(s.to_string()))
        };
        let mut map = Map::new();
        map.insert("program".into(), Value::String(self.program().to_string()));
        map.insert("origin".into(), Value::String(self.origin.to_string()));
        map.insert("host".into(), text(&self.host));
        map.insert("words".into(), words(&self.words));
        if include_args {
            map.insert("args".into(), words(self.args()));
        }
        // Assignments bind a name other commands may expand (`eval "$X"`, `bash -c "$X"`,
        // `ssh host "$X"`): the projection cannot see the consumer, so they go over whole.
        let mut assigns = Map::new();
        for (name, w) in self.assigns.iter() {
            assigns.insert(name.clone(), w.to_json());
        }
        map.insert("assigns".into(), Value::Object(assigns));
        map.insert(
            "redirects".into(),
            Value::Array(self.redirects.iter().map(pair).collect()),
        );
        map.insert("cwd".into(), text(&self.cwd));
        map.insert("cwd_unsettled".into(), Value::Bool(self.cwd_unsettled));
        map.insert(
            "wrapped".into(),
            Value::Array(
                self.wrapped
                    .iter()
                    .map(|w| Value::String(w.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "stdin_body".into(),
            self.stdin_body.as_ref().map_or(Value::Null, |(body, lit)| {
                // Only a quoted delimiter (`lit`) makes the body pure data: an unquoted one still expands `$(...)`, backticks and
                // `${...}` inside it — text that RUNS — so it stays whole like a dynamic word. And only where its output cannot
                // reach a non-data consumer downstream: the caller passes `stdin_data` as None for `cat <<'EOF' | bash`, whose
                // body is code at bash though cat is a data program — and `stdin_narrowable` keeps it whole where a write
                // redirect, an argument list or an argv match can reach it as judged content.
                let body = match (stdin_data, lit) {
                    (Some(cap), true) => narrowed_literal(body, cap),
                    _ => body.clone(),
                };
                Value::Array(vec![Value::String(body), Value::Bool(*lit)])
            }),
        );
        map.insert(
            "piped_from".into(),
            self.piped_from
                .map_or(Value::Null, |idx| Value::Number((idx as u64).into())),
        );
        map.insert(
            "cwds".into(),
            self.cwds.as_ref().map_or(Value::Null, |cwds| {
                Value::Array(
                    cwds.iter()
                        .map(|c| {
                            c.as_deref()
                                .map_or(Value::Null, |s| Value::String(s.to_string()))
                        })
                        .collect(),
                )
            }),
        );
        if self.cwds.as_ref().is_some_and(|cwds| cwds.len() > 1) {
            map.insert("cwd_reached".into(), Value::from(self.cwd_reached.clone()));
        }
        Value::Object(map)
    }
}

/// One `for`, `while` or `until` loop of the call (`ShellRead.loop_bodies` in `host.d.ts`). The commands it runs once
/// per iteration are `commands[first..end]`: a `while`/`until` from its keyword (its condition runs every time round),
/// a `for` from its `do`, with every substitution inside them. `items` is a `for`'s list past `in`; None for a
/// `while`/`until` and for a `for` that names no list (`for x; do`, `for ((...))`). Kind `xargs`: an xargs that starts its
/// command once per input item (-I, -n 1, -L 1), over that command.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopBody {
    pub kind: &'static str,
    pub items: Option<Vec<Word>>,
    pub first: usize,
    pub end: usize,
}

impl LoopBody {
    /// [`LoopBody`]'s JSON with `items` words whole: a `for` list's items are bound to a name the loop's commands may
    /// expand (`eval "$x"`), a consumer the projection cannot see, so they are shared bindings like `assigns` and never
    /// narrow.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("kind".into(), Value::String(self.kind.to_string()));
        map.insert(
            "items".into(),
            self.items
                .as_ref()
                .map_or(Value::Null, |items| {
                    Value::Array(items.iter().map(Word::to_json).collect())
                }),
        );
        map.insert("first".into(), Value::Number(self.first.into()));
        map.insert("end".into(), Value::Number(self.end.into()));
        Value::Object(map)
    }
}

/// Parsed shell command reading (`ShellRead` in `host.d.ts`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Read {
    pub commands: Vec<Command>,
    pub unread: Option<String>,
    pub unread_line: Option<usize>,
    pub scripts: Vec<(String, String)>,
    pub bound: BTreeMap<String, String>,
    pub assigned: Vec<Word>,
    pub loops: u64,
    pub loop_bodies: Vec<LoopBody>,
    pub cwd_unsettled: bool,
    /// The text holds something that may move the shell and that the reader does not follow: pushd, source, a trap or an
    /// alias with a cd in it, autocd, a variable that spells a cd. No list of the cds it names says where a command runs.
    pub moved_unseen: bool,
    pub(super) cwd_control: bool,
    pub(super) cwd_change: bool,
    /// A form `folders` does not follow.
    pub(super) cwd_opaque: bool,
    /// A relative cd may land outside its folder: a CDPATH, the caller's or one the text names, or `cdable_vars`.
    pub(super) cd_searches: bool,
    /// [`ShellReadConfig::dirs_on_disk`].
    pub(super) dirs_on_disk: bool,
    /// A shell of the text resolves `..` physically (`set -P`): past a link that is not the path's own parent.
    pub(super) cd_physical: bool,
    /// Every folder a cd read so far names; None once one cannot be said.
    pub(super) cds: Option<Vec<String>>,
    /// Map from a `mktemp -d` resolved template path to the parent directory that must exist on disk for `mktemp` to succeed.
    pub(super) cd_needs: BTreeMap<String, String>,
    /// Every variable the text gives a value: whether that is once, and surely a folder made below a parent it names.
    pub(super) made_vars: BTreeMap<String, bool>,
    pub(super) floor: usize,
    pub(super) cap: usize,
}

impl Read {
    pub fn cwd_control(&self) -> bool {
        self.cwd_control
    }

    pub fn to_json(&self) -> Value {
        match self.to_json_within(usize::MAX) {
            Ok(value) => value,
            Err(_) => unreachable!("no answer passes usize::MAX bytes"),
        }
    }

    pub fn to_json_within(&self, max_bytes: usize) -> Result<Value, OverCap> {
        self.read_json(max_bytes, false, None)
    }

    /// Nested script readers need all commands and the two uncertainty signals, not the
    /// top-level script and binding tables. Send argv once: args is exactly words[1..].
    pub fn commands_json_within(&self, max_bytes: usize) -> Result<Value, OverCap> {
        self.read_json(max_bytes, true, None)
    }

    /// Compact nested-script projection for `hub-cost`: represents plain literal words as bare
    /// strings, packs word flags (`dynamic=1 | glob=2 | split=4`) only when non-zero, omits
    /// fields matching defaults against `base_cwd`, and drops fields unused by script inspection
    /// (`redirects`, `wrapped`, `host`, `piped_from`, `literal_prefix`, non-`NODE_OPTIONS`
    /// assigns). Cuts a ~27 KiB script answer by ~10x in JSON bytes and QuickJS heap objects.
    pub fn script_commands_json_within(
        &self,
        max_bytes: usize,
        base_cwd: Option<&str>,
    ) -> Result<Value, OverCap> {
        fn compact_word(w: &Word) -> Value {
            let flags =
                u8::from(w.dynamic) | (u8::from(w.glob) << 1) | (u8::from(w.split) << 2);
            if flags == 0 {
                Value::String(w.text.clone())
            } else {
                Value::Array(vec![
                    Value::String(w.text.clone()),
                    Value::Number(flags.into()),
                ])
            }
        }
        let mut used = 64usize
            .saturating_add(base_cwd.map_or(4, |s| s.len().saturating_add(2)))
            .saturating_add(self.unread.as_deref().map_or(4, |s| s.len().saturating_add(2)));
        if used > max_bytes {
            return Err(OverCap {
                cap: max_bytes,
                counted: used,
            });
        }
        let mut commands = Vec::with_capacity(self.commands.len());
        for command in &self.commands {
            let prog = command.program();
            let default_prog = command
                .words
                .first()
                .is_some_and(|w| !w.dynamic && !w.glob && !w.split && w.text == prog);
            let default_origin = command.origin == "local";
            let default_cwd = command.cwd.as_deref() == base_cwd;
            let default_cwds = match (&command.cwd, &command.cwds) {
                (Some(c), Some(list)) => {
                    list.len() == 1 && list[0].as_deref() == Some(c.as_str())
                }
                (None, Some(list)) => list.is_empty(),
                (None, None) => true,
                _ => false,
            };
            let node_opts = command.assigns.get("NODE_OPTIONS");
            let words = Value::Array(command.words.iter().map(compact_word).collect());
            let entry = if default_prog
                && default_origin
                && default_cwd
                && default_cwds
                && node_opts.is_none()
                && command.stdin_body.is_none()
            {
                words
            } else {
                let mut map = Map::new();
                map.insert("w".into(), words);
                if !default_prog {
                    map.insert("p".into(), Value::String(prog.to_string()));
                }
                if !default_origin {
                    map.insert("o".into(), Value::String(command.origin.to_string()));
                }
                if !default_cwd {
                    map.insert(
                        "c".into(),
                        command
                            .cwd
                            .as_deref()
                            .map_or(Value::Null, |s| Value::String(s.to_string())),
                    );
                }
                if !default_cwds {
                    map.insert(
                        "cs".into(),
                        command.cwds.as_ref().map_or(Value::Null, |cwds| {
                            Value::Array(
                                cwds.iter()
                                    .map(|c| {
                                        c.as_deref().map_or(Value::Null, |s| {
                                            Value::String(s.to_string())
                                        })
                                    })
                                    .collect(),
                            )
                        }),
                    );
                }
                if let Some(w) = node_opts {
                    map.insert("no".into(), compact_word(w));
                }
                if let Some((body, lit)) = &command.stdin_body {
                    map.insert(
                        "s".into(),
                        Value::Array(vec![Value::String(body.clone()), Value::Bool(*lit)]),
                    );
                }
                Value::Object(map)
            };
            let len = entry.to_string().len().saturating_add(1);
            if used.saturating_add(len) > max_bytes {
                return Err(OverCap {
                    cap: max_bytes,
                    counted: used.saturating_add(len),
                });
            }
            used = used.saturating_add(len);
            commands.push(entry);
        }
        let mut map = Map::new();
        map.insert("compact".into(), Value::Bool(true));
        map.insert(
            "base_cwd".into(),
            base_cwd.map_or(Value::Null, |s| Value::String(s.to_string())),
        );
        map.insert("commands".into(), Value::Array(commands));
        map.insert("unread".into(), Value::from(self.unread.as_deref()));
        map.insert("cwd_unsettled".into(), Value::Bool(self.cwd_unsettled));
        Ok(Value::Object(map))
    }

    fn read_json(&self, max_bytes: usize, commands_only: bool, data: Option<usize>) -> Result<Value, OverCap> {
        struct JsonByteLen(usize);
        impl std::io::Write for JsonByteLen {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(buf.len());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut used = 0usize;
        let mut count = |value: &Value| -> Result<(), OverCap> {
            let left = max_bytes.saturating_sub(used);
            let mut measured = JsonByteLen(0);
            let len = match serde_json::to_writer(&mut measured, value) {
                Ok(()) => measured.0,
                Err(_) => usize::MAX,
            };
            if len > left {
                return Err(OverCap {
                    cap: max_bytes,
                    counted: used.saturating_add(len),
                });
            }
            used = used.saturating_add(len);
            Ok(())
        };
        // producer index -> the command reading its pipe, so a here-document body can be kept
        // whole where its output reaches a consumer that is not a data program (`cat <<'EOF' | bash`).
        let mut consumer_of: Vec<Option<usize>> = vec![None; self.commands.len()];
        for (at, command) in self.commands.iter().enumerate() {
            if let Some(from) = command.piped_from {
                if let Some(slot) = consumer_of.get_mut(from) {
                    *slot = Some(at);
                }
            }
        }
        let mut commands = Vec::with_capacity(self.commands.len());
        for (at, command) in self.commands.iter().enumerate() {
            let stdin_data = data.filter(|_| !output_reaches_nondata(&consumer_of, &self.commands, at));
            let value = command.command_json_data(!commands_only, stdin_data);
            count(&value)?;
            commands.push(value);
        }
        let mut map = Map::new();
        map.insert("commands".into(), Value::Array(commands));
        map.insert("unread".into(), Value::from(self.unread.as_deref()));
        map.insert("cwd_unsettled".into(), Value::Bool(self.cwd_unsettled));
        if self.moved_unseen {
            map.insert("moved_unseen".into(), Value::Bool(true));
        }
        if commands_only {
            return Ok(Value::Object(map));
        }
        let mut scripts = Vec::with_capacity(self.scripts.len());
        for (program, text) in &self.scripts {
            let value = Value::Array(vec![
                Value::String(program.clone()),
                Value::String(text.clone()),
            ]);
            count(&value)?;
            scripts.push(value);
        }
        // `assigned` words bind names the loop and later commands may expand: shared bindings, whole like `assigns` and
        // loop items.
        let mut assigned = Vec::with_capacity(self.assigned.len());
        for word in &self.assigned {
            let value = word.to_json();
            count(&value)?;
            assigned.push(value);
        }
        let mut bound = Map::new();
        for (k, v) in &self.bound {
            let val = Value::String(v.clone());
            count(&val)?;
            bound.insert(k.clone(), val);
        }
        map.insert("scripts".into(), Value::Array(scripts));
        map.insert("bound".into(), Value::Object(bound));
        map.insert("assigned".into(), Value::Array(assigned));
        map.insert("loops".into(), Value::Number(self.loops.into()));
        Ok(Value::Object(map))
    }

    /// Like [`Read::to_json_within`], plus the hosted-rule `loop_bodies`, `unread_line`, `cwd_need`, `cwd_unknown_cd`,
    /// and `cwd_unknown_may_stay` fields consumed by `shell.parse`.
    /// Kept separate from `to_json_within` so shellread JSON parity remains byte/field exact.
    pub fn to_json_with_loops_within(&self, max_bytes: usize) -> Result<Value, OverCap> {
        let mut val = self.to_json_within(max_bytes)?;
        self.attach_hosted_fields(&mut val, max_bytes)?;
        Ok(val)
    }

    /// [`Read::to_json_with_loops_within`] for `shell.parse`: past `data_bytes` the quoted here-document body of a bare stdin-to-stdout transform — a [`Command::data_program`] with no arguments and no write redirect, where the body cannot reach a non-data consumer downstream — goes over as its length and first line ([`narrowed_literal`]); the 205 KB answers a rule read cost more CPU than the rules' own.
    pub fn to_json_with_loops_data_within(&self, max_bytes: usize, data_bytes: usize) -> Result<Value, OverCap> {
        // A reading the parser could not finish cannot prove where a literal flows: nothing narrows.
        let data = self.unread.is_none().then_some(data_bytes);
        let mut val = self.read_json(max_bytes, false, data)?;
        self.attach_hosted_fields(&mut val, max_bytes)?;
        Ok(val)
    }

    fn attach_hosted_fields(&self, val: &mut Value, max_bytes: usize) -> Result<(), OverCap> {
        if let Some(arr) = val.get_mut("commands").and_then(Value::as_array_mut) {
            for (cmd, json_cmd) in self.commands.iter().zip(arr.iter_mut()) {
                let Some(obj) = json_cmd.as_object_mut() else { continue };
                if !cmd.cwd_need.is_empty() && cmd.cwds.as_ref().is_some_and(|cwds| cwds.len() > 1) {
                    obj.insert("cwd_need".into(), Value::from(cmd.cwd_need.clone()));
                }
                if let Some(ref cd) = cmd.cwd_unknown_cd {
                    obj.insert("cwd_unknown_cd".into(), Value::String(cd.clone()));
                }
                if !cmd.made_dirs.is_empty() {
                    obj.insert("made_dirs".into(), cmd.made_dirs.iter().map(|(w, dir, need)| (w.clone(), Value::from(vec![dir.clone(), need.clone()]))).collect());
                }
                if cmd.cwd_unknown_may_stay {
                    obj.insert("cwd_unknown_may_stay".into(), Value::Bool(true));
                }
            }
        }
        let bodies = self.loops_json(val, max_bytes)?;
        if let Value::Object(ref mut map) = val {
            map.insert("loop_bodies".into(), Value::Array(bodies));
            if let Some(line) = self.unread_line {
                map.insert("unread_line".into(), Value::Number(line.into()));
            }
        }
        Ok(())
    }

    /// The `loop_bodies` values that fit `max_bytes` beside `val`, or the [`OverCap`] the first one past it gives.
    fn loops_json(&self, val: &Value, max_bytes: usize) -> Result<Vec<Value>, OverCap> {
        let mut used = serde_json::to_vec(val).map(|b| b.len()).unwrap_or(0);
        let mut loop_bodies = Vec::with_capacity(self.loop_bodies.len());
        for body in &self.loop_bodies {
            let item = body.to_json();
            let len = serde_json::to_vec(&item).map(|b| b.len()).unwrap_or(0);
            if used.saturating_add(len) > max_bytes {
                return Err(OverCap {
                    cap: max_bytes,
                    counted: used.saturating_add(len),
                });
            }
            used = used.saturating_add(len);
            loop_bodies.push(item);
        }
        Ok(loop_bodies)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverCap {
    pub cap: usize,
    pub counted: usize,
}

impl std::fmt::Display for OverCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "its answer is more than {} bytes of JSON ({} counted when the reader stopped), past its cap of {}",
            self.cap, self.counted, self.cap
        )
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Assigns {
    entries: Vec<(String, Word)>,
    at: HashMap<String, usize>,
}

impl Assigns {
    pub(super) fn set(&mut self, key: String, value: Word) {
        match self.at.get(&key) {
            Some(&k) => self.entries[k].1 = value,
            None => {
                self.at.insert(key.clone(), self.entries.len());
                self.entries.push((key, value));
            }
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, Word)> {
        self.entries.iter()
    }

    pub fn get(&self, key: &str) -> Option<&Word> {
        self.at.get(key).map(|&k| &self.entries[k].1)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub(super) fn looks_up(words: &[Word]) -> bool {
    for w in &words[1..] {
        if w.dynamic || w.text == "--" || !w.text.starts_with('-') || w.text.starts_with("--") {
            return false;
        }
        if w.text.contains('v') || w.text.contains('V') {
            return true;
        }
    }
    false
}

fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

fn py_lstrip(text: &str) -> &str {
    text.trim_start_matches(is_py_space)
}

fn partition<'t>(text: &'t str, sep: &str) -> (&'t str, bool, &'t str) {
    match text.find(sep) {
        Some(at) => (&text[..at], true, &text[at + sep.len()..]),
        None => (text, false, ""),
    }
}

fn ssh_valued(t: &str) -> bool {
    let chars: Vec<char> = t.chars().collect();
    chars.len() == 2 && SSH_VALUED.contains(chars[1])
}

pub(super) fn ssh_local_commands(args: &[Word], require_definite: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let word = &args[i];
        let t = word.text.as_str();
        if t == "--" || !(t.starts_with('-') && t.chars().count() > 1) {
            break;
        }
        let (opt, uncertain) = if let Some(value) = args.get(i + 1).filter(|_| t == "-o") {
            (value.text.as_str(), value.dynamic || value.glob)
        } else if let Some(rest) = t.strip_prefix("-o") {
            (rest, word.dynamic || word.glob)
        } else {
            ("", word.dynamic || word.glob)
        };
        if require_definite && (t == "-o" && i + 1 == args.len() || uncertain) {
            return None;
        }
        if !opt.is_empty() {
            let stripped = py_lstrip(opt);
            let (key, val) = match stripped.find(|c: char| c == '=' || is_py_space(c)) {
                Some(at) => {
                    let rest = py_lstrip(&stripped[at..]);
                    let rest = rest.strip_prefix('=').unwrap_or(rest);
                    (&stripped[..at], py_strip(rest))
                }
                None => (stripped, ""),
            };
            let key = key.to_lowercase();
            if (key == "proxycommand" || key == "localcommand")
                && !val.is_empty()
                && val.to_lowercase() != "none"
            {
                out.push(val.to_string());
            }
        }
        i += if ssh_valued(t) { 2 } else { 1 };
    }
    Some(out)
}

fn ssh_destination(args: &[Word]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--" {
            return (i + 1 < args.len()).then_some(i + 1);
        }
        if t.starts_with('-') && t.chars().count() > 1 {
            i += if ssh_valued(t) { 2 } else { 1 };
            continue;
        }
        return Some(i);
    }
    None
}

pub(super) fn ssh_command(args: &[Word]) -> String {
    match ssh_destination(args) {
        None => String::new(),
        Some(at) => args[at + 1..]
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    }
}

pub(super) fn ssh_host(args: &[Word]) -> Option<String> {
    let at = ssh_destination(args)?;
    if args[at].dynamic {
        return None;
    }
    let text = args[at]
        .text
        .strip_prefix("ssh://")
        .unwrap_or(&args[at].text);
    let host = text.rsplit_once('@').map_or(text, |(_, h)| h);
    let host = partition(host, ":").0;
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn ssh_local_commands_parses_whitespace_before_equals_and_tab_separators() {
        let env = BTreeMap::new();
        for (cmd, expected) in [
            ("ssh -o 'ProxyCommand FOO=1 evil_cmd' host", "evil_cmd"),
            ("ssh -o 'LocalCommand A=1 other_cmd' host", "other_cmd"),
            ("ssh -o 'ProxyCommand\ttab_cmd' host", "tab_cmd"),
            ("ssh -o 'ProxyCommand = eq_cmd' host", "eq_cmd"),
            ("ssh -o 'ProxyCommand=FOO=1 eq_env_cmd' host", "eq_env_cmd"),
        ] {
            let parsed = crate::shell::read(cmd, None, &env, 4);
            assert!(
                parsed
                    .commands
                    .iter()
                    .any(|c| c.program() == expected && c.origin == "shell-c"),
                "{cmd}: expected local command {expected:?}, got {:?}",
                parsed
                    .commands
                    .iter()
                    .map(|c| (c.program(), c.origin))
                    .collect::<Vec<_>>()
            );
        }
        let routes = crate::shell::read_local_routes(
            "ssh -o 'ProxyCommand FOO=1 route_cmd' host",
            ShellReadConfig::default(),
        )
        .unwrap();
        assert!(
            routes
                .commands
                .iter()
                .any(|c| c.program() == "route_cmd" && c.origin == "shell-c"),
            "read_local_routes must see ProxyCommand with '=' in its value"
        );
    }
}
