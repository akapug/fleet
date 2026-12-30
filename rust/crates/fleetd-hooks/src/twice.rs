//! What stands in two places, found by the machine in any language: in an area as a whole, and in what an agent just wrote.
//!
//! Text is read as words and signs. The names a writer picks (variables, types, the function's own name) count only by where
//! they come back, the names it calls count as they are: a copy whose variables were renamed is still a copy. Lines that
//! start with `//` or `#` are left out. A copy that also says the same in its types, paths and strings is told as one; where
//! only the shape is the same, the note says that.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// One file: its path and its text.
pub type Source = (String, String);

/// Lines `from` to `to` of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub path: String,
    pub from: usize,
    pub to: usize,
}

/// The same run of words and signs in two places.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Twice {
    pub here: Span,
    pub there: Span,
    pub words: usize,
    /// Only names the writer picks for values differ, if any; else the two have no more than their shape in common.
    pub exact: bool,
}

struct Text {
    path: String,
    /// The line of each word or sign.
    line: Vec<usize>,
    /// One number per window of words that starts there.
    windows: Vec<u64>,
    /// What each word or sign has to read in a copy that says the same ([`meant`]); empty, as `line` is, for a text that
    /// shares no window with what is looked for.
    meant: Vec<u64>,
}

/// Hashes the two maps that are asked once for each word of a checkout, where the standard hasher took a fifth of a look:
/// a window's number is mixed already and stands for itself, a name is folded byte by byte.
#[derive(Default)]
struct Plain(u64);

impl Hasher for Plain {
    fn write(&mut self, bytes: &[u8]) {
        self.0 = bytes.iter().fold(self.0, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type Quick<K, V> = HashMap<K, V, BuildHasherDefault<Plain>>;

const PRIME: u64 = 0x0100_0000_01b3;
/// What one step of the window multiplies by: odd, with bits all over.
const STEP: u64 = 0x9e37_79b9_7f4a_7c15;

fn number(bytes: &[u8]) -> u64 {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
    (h ^ (h >> 32)).wrapping_mul(STEP)
}

/// Each word or sign of a text with its 1-based line and byte offset, blanks and whole-line comments left out.
fn words_at(text: &str) -> Vec<(&str, usize, usize)> {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::with_capacity(text.len() / 5);
    let mut line_start = 0usize;
    for (i, raw_line) in text.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let mut rest = line.trim_start();
        if !rest.starts_with("//") && !rest.starts_with('#') {
            while let Some(c) = rest.chars().next() {
                let at = line_start + (line.len() - rest.len());
                let end = if part(c) { rest.find(|c| !part(c)).unwrap_or(rest.len()) } else { c.len_utf8() };
                out.push((&rest[..end], i + 1, at));
                rest = rest[end..].trim_start();
            }
        }
        line_start += raw_line.len() + 1;
    }
    out
}

/// Each word or sign of a text with its line, blanks and whole-line comments left out.
fn words(text: &str) -> Vec<(&str, usize)> {
    words_at(text).into_iter().map(|(w, l, _)| (w, l)).collect()
}

fn is_word(words: &[(&str, usize)], i: usize) -> bool {
    words.get(i).is_some_and(|(w, _)| w.starts_with(|c: char| c.is_alphabetic() || c == '_'))
}

/// A name that is called: before a bracket or after a dot, and not the name being given to something ("fn name(").
fn called(words: &[(&str, usize)], i: usize) -> bool {
    let sign = |i: usize| words.get(i).map_or("", |(w, _)| w);
    is_word(words, i) && ((matches!(sign(i + 1), "(" | "!") && !(i > 0 && is_word(words, i - 1))) || (i > 0 && sign(i - 1) == "."))
}

/// Words a language gives and no writer picks: another one in their place says another thing.
const GIVEN: &[&str] = &[
    "bool", "char", "str", "string", "int", "uint", "float", "number", "boolean", "bytes", "byte", "rune", "error", "any", "object",
    "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f32", "f64", "int32", "int64", "uint32",
    "uint64", "float32", "float64", "dict", "list", "set", "tuple", "map", "true", "false", "null", "nil", "undefined", "void", "self",
    "super", "crate", "this", "if", "else", "elif", "while", "for", "loop", "in", "of", "match", "switch", "case", "return", "break",
    "continue", "let", "const", "var", "mut", "static", "async", "await", "move", "ref", "unsafe", "and", "or", "not", "is", "try",
    "except", "catch", "finally", "raise", "throw", "yield", "with", "go", "defer", "select", "chan", "new", "del",
];

/// Byte spans `[start, end)` of string and char literals in `text`, skipping line and block comments so quotes
/// inside comments, Rust raw strings, Python triple quotes, Go raw backticks, escaped char literals, and JS
/// template interpolations never desync [`meant`].
fn literal_spans(path: &str, text: &str) -> Vec<(usize, usize)> {
    let ext = Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("");
    let (is_rs, is_go) = (ext == "rs", ext == "go");
    let has_triple = matches!(ext, "py" | "pyi" | "kt" | "kts" | "scala" | "swift" | "dart" | "ex" | "exs");
    let hash_comment = matches!(ext, "py" | "pyi" | "sh" | "bash" | "zsh" | "rb" | "yml" | "yaml" | "toml");
    let has_template = matches!(ext, "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs");
    let b = text.as_bytes();
    let n = b.len();
    let mut spans = Vec::new();
    let mut tpl_braces: Vec<usize> = Vec::new();
    let mut i = 0;

    let scan_template_chunk = |b: &[u8], mut p: usize, spans: &mut Vec<(usize, usize)>, tpl_braces: &mut Vec<usize>| -> usize {
        let start = p;
        while p < b.len() {
            if b[p] == b'\\' && p + 1 < b.len() {
                p += 2;
            } else if b[p] == b'`' {
                spans.push((start, p + 1));
                return p + 1;
            } else if b[p] == b'$' && p + 1 < b.len() && b[p + 1] == b'{' {
                spans.push((start, p));
                tpl_braces.push(0);
                return p + 2;
            } else {
                p += 1;
            }
        }
        spans.push((start, p));
        p
    };

    while i < n {
        if let Some(depth) = tpl_braces.last_mut() {
            if b[i] == b'{' {
                *depth += 1;
                i += 1;
                continue;
            }
            if b[i] == b'}' {
                if *depth == 0 {
                    tpl_braces.pop();
                    i = scan_template_chunk(b, i + 1, &mut spans, &mut tpl_braces);
                } else {
                    *depth -= 1;
                    i += 1;
                }
                continue;
            }
        }
        if (!hash_comment && b[i] == b'/' && i + 1 < n && b[i + 1] == b'/') || (hash_comment && b[i] == b'#') {
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if !hash_comment && b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if is_rs && b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && i + 1 < n && b[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if is_rs && (i == 0 || !is_ident_cont(b[i - 1])) {
            let r_at = if b[i] == b'r' {
                Some(i)
            } else if matches!(b[i], b'b' | b'c') && i + 1 < n && b[i + 1] == b'r' {
                Some(i + 1)
            } else {
                None
            };
            if let Some(r_pos) = r_at {
                let mut h = r_pos + 1;
                while h < n && b[h] == b'#' {
                    h += 1;
                }
                if h < n && b[h] == b'"' {
                    let hashes = h - (r_pos + 1);
                    let start = i;
                    i = h + 1;
                    while i < n {
                        if b[i] == b'"' && b[i + 1..].len() >= hashes && b[i + 1..i + 1 + hashes].iter().all(|&c| c == b'#') {
                            i += 1 + hashes;
                            break;
                        }
                        i += 1;
                    }
                    spans.push((start, i));
                    continue;
                }
            }
        }
        if has_triple && (b[i] == b'"' || b[i] == b'\'') && i + 2 < n && b[i + 1] == b[i] && b[i + 2] == b[i] {
            let q = b[i];
            let start = i;
            i += 3;
            while i < n {
                if b[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if b[i] == q && i + 2 < n && b[i + 1] == q && b[i + 2] == q {
                    i += 3;
                    break;
                } else {
                    i += 1;
                }
            }
            spans.push((start, i));
            continue;
        }
        if b[i] == b'"' {
            let start = i;
            i += 1;
            while i < n {
                if b[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if b[i] == b'"' {
                    i += 1;
                    break;
                } else if !is_rs && b[i] == b'\n' {
                    break;
                } else {
                    i += 1;
                }
            }
            spans.push((start, i));
            continue;
        }
        if !is_rs && b[i] == b'`' {
            if has_template {
                i = scan_template_chunk(b, i + 1, &mut spans, &mut tpl_braces);
            } else {
                let start = i;
                i += 1;
                while i < n {
                    if !is_go && b[i] == b'\\' && i + 1 < n {
                        i += 2;
                    } else if b[i] == b'`' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                spans.push((start, i));
            }
            continue;
        }
        if b[i] == b'\'' {
            if is_rs || is_go {
                let start = i;
                if i + 2 < n && b[i + 1] == b'\\' {
                    let mut p = i + 2;
                    if p < n && b[p] != b'\n' {
                        p += 1;
                        while p < n && p - start <= 14 && b[p] != b'\'' && b[p] != b'\n' {
                            p += 1;
                        }
                        if p < n && b[p] == b'\'' {
                            i = p + 1;
                            spans.push((start, i));
                            continue;
                        }
                    }
                } else if let Some(ch) = text[i + 1..].chars().next().filter(|&c| c != '\n' && c != '\'') {
                    let after = i + 1 + ch.len_utf8();
                    if after < n && b[after] == b'\'' {
                        i = after + 1;
                        spans.push((start, i));
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            let start = i;
            i += 1;
            while i < n {
                if b[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if b[i] == b'\'' {
                    i += 1;
                    break;
                } else if b[i] == b'\n' {
                    break;
                } else {
                    i += 1;
                }
            }
            spans.push((start, i));
            continue;
        }
        i += 1;
    }
    spans
}

/// What each word or sign has to read in a copy that says the same: 0 for a name picked for a value or for the function
/// itself, else the word. Types, paths, what is called, numbers and the words of a string count as they are written.
fn meant(path: &str, text: &str, words_off: &[(&str, usize, usize)], words: &[(&str, usize)]) -> Vec<u64> {
    let spans = literal_spans(path, text);
    let sign = |i: usize| words.get(i).map_or("", |(w, _)| *w);
    let mut span_idx = 0usize;
    let mut out = Vec::with_capacity(words.len());
    for (i, &(word, _, at)) in words_off.iter().enumerate() {
        while span_idx < spans.len() && spans[span_idx].1 <= at {
            span_idx += 1;
        }
        let inside = span_idx < spans.len() && at >= spans[span_idx].0;
        let back = |n: usize| i.checked_sub(n).map_or("", sign);
        let in_path = (sign(i + 1) == ":" && sign(i + 2) == ":") || (back(1) == ":" && back(2) == ":");
        let picked = is_word(words, i) && !called(words, i) && !inside && !in_path
            && !word.trim_start_matches('_').starts_with(char::is_uppercase) && !GIVEN.contains(&word);
        out.push(if picked { 0 } else { number(word.as_bytes()) });
    }
    out
}

/// `wanted` asks whether a window of this text is looked for: most files of a checkout hold none of the area's, and their
/// lines and meanings, two thirds of the work on a file, are then left out.
fn read(path: &str, text: &str, window: usize, wanted: impl Fn(&u64) -> bool) -> Text {
    let words_off = words_at(text);
    let words: Vec<(&str, usize)> = words_off.iter().map(|&(w, l, _)| (w, l)).collect();
    // A picked name counts by how far back it stood before; one that did not stand before within the window counts as new.
    let new = number(b"a name");
    let mut value: Vec<u64> = Vec::with_capacity(words.len());
    // Where a picked name comes back after it stood here: 0 when it does not.
    let mut next: Vec<usize> = vec![0; words.len()];
    let mut last: Quick<&str, usize> = Quick::default();
    for (i, (word, _)) in words.iter().enumerate() {
        value.push(if is_word(&words, i) && !called(&words, i) {
            match last.insert(word, i) {
                Some(at) if i - at < window => {
                    next[at] = i;
                    number(&(i - at).to_le_bytes())
                }
                _ => new,
            }
        } else {
            number(word.as_bytes())
        });
    }
    // The number of the window at `start` is the sum of value * STEP^place. Going on by one drops the first word, and the
    // place where that word's name comes back is a new name from then on.
    let count = (words.len() + 1).saturating_sub(window);
    let mut power = Vec::with_capacity(words.len());
    let mut p = 1_u64;
    for _ in 0..words.len() {
        power.push(p);
        p = p.wrapping_mul(STEP);
    }
    // STEP is odd, so it has an inverse: Newton's rule doubles the right bits each time.
    let back = (0..6).fold(STEP, |x, _| x.wrapping_mul(2_u64.wrapping_sub(STEP.wrapping_mul(x))));
    let mut sum = (0..window.min(words.len())).fold(0_u64, |s, i| s.wrapping_add(value[i].wrapping_mul(power[i])));
    let mut unpower = 1_u64;
    let mut windows = Vec::with_capacity(count);
    for start in 0..count {
        windows.push(sum.wrapping_mul(unpower));
        sum = sum.wrapping_sub(value[start].wrapping_mul(power[start]));
        let again = next[start];
        if again > 0 {
            sum = sum.wrapping_add(new.wrapping_sub(value[again]).wrapping_mul(power[again]));
            value[again] = new;
        }
        if let Some(v) = value.get(start + window) {
            sum = sum.wrapping_add(v.wrapping_mul(power[start + window]));
        }
        unpower = unpower.wrapping_mul(back);
    }
    let (line, meant) = if windows.iter().any(wanted) {
        (words.iter().map(|(_, l)| *l).collect(), meant(path, text, &words_off, &words))
    } else {
        (Vec::new(), Vec::new())
    };
    Text { path: path.to_owned(), line, windows, meant }
}

/// Runs of at least `window` words of `area` that stand a second time in it or in `rest`, those that say the same before
/// those of one shape, then the most lines first. `window` is at least 1. `rest` is read one file at a time.
pub fn twice(area: &[Source], rest: impl IntoIterator<Item = Source>, window: usize) -> Vec<Twice> {
    let window = window.max(1);
    let area: Vec<Text> = area.iter().map(|(p, t)| read(p, t, window, |_| true)).collect();
    // The first place each window of the area stands at.
    let mut first: Quick<u64, (usize, usize)> = Quick::default();
    let mut found = Vec::new();
    for (t, text) in area.iter().enumerate() {
        let mut i = 0;
        while i < text.windows.len() {
            i += match first.get(&text.windows[i]) {
                // A run never reaches into itself: "a, a, a" is no copy.
                Some(&(o, j)) if o != t || i - j >= window => {
                    copy(&area[o], j, text, i, if o == t { i - j } else { usize::MAX }, window, &mut found)
                }
                Some(_) => 1,
                None => {
                    first.insert(text.windows[i], (t, i));
                    1
                }
            };
        }
    }
    for (path, text) in rest {
        let text = read(&path, &text, window, |w| first.contains_key(w));
        if text.meant.is_empty() {
            continue;
        }
        let mut i = 0;
        while i < text.windows.len() {
            i += first.get(&text.windows[i]).map_or(1, |&(o, j)| copy(&area[o], j, &text, i, usize::MAX, window, &mut found));
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse((f.exact, f.here.to - f.here.from, f.words)));
    found
}

/// Notes the run that starts at word `j` of `here` and word `i` of `there`, at most `most` words long; answers its length.
fn copy(here: &Text, j: usize, there: &Text, i: usize, most: usize, window: usize, found: &mut Vec<Twice>) -> usize {
    let same = here.windows[j..].iter().zip(&there.windows[i..]).take_while(|(a, b)| a == b).count();
    let words = (same + window - 1).min(most);
    let span = |text: &Text, at: usize| Span { path: text.path.clone(), from: text.line[at], to: text.line[at + words - 1] };
    let exact = here.meant[j..j + words] == there.meant[i..i + words];
    found.push(Twice { here: span(here, j), there: span(there, i), words, exact });
    words
}

/// How long git may take to name the changed lines or the files.
const GIT_WAIT: Duration = Duration::from_secs(10);
const SHOWN: usize = 5;
/// A shorter name stands in too many files to tell one from another.
const TELLING: usize = 7;
/// So many names of one stretch are looked for together.
const TOGETHER: usize = 4;
const USAGE: &str = "usage: fleetd twice WORDS FILE\n       fleetd twice [--whole [MIN_WORDS]] [--calls [THRESHOLD]] FILE\nwhat the lines or functions changed in FILE (against HEAD) hold that stands elsewhere in its checkout";

fn read_utf8(path: &Path) -> Result<String, String> {
    let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| format!("{}: {e}", path.display()))?;
    String::from_utf8(bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = fleetd_infra::child::bounded(Command::new("git").arg("-C").arg(root).args(args), None, GIT_WAIT).map_err(|e| format!("git: {e}"))?;
    // git grep ends with 1 when no file holds the words.
    if out.ok() || (args[0] == "grep" && out.code() == Some(1)) { Ok(out.out_text()) } else { Err(format!("git {}: {}", args.join(" "), out.err_text().trim())) }
}

/// The first and the last line of something.
type Lines = (usize, usize);

/// The new side of each hunk of a `git diff -U0`.
fn changed(diff: &str) -> Vec<Lines> {
    let hunk = |line: &str| {
        let side = line.strip_prefix("@@ ")?.split(' ').find_map(|w| w.strip_prefix('+'))?;
        let (from, count) = side.split_once(',').unwrap_or((side, "1"));
        let (from, count): (usize, usize) = (from.parse().ok()?, count.parse().ok()?);
        (count > 0).then(|| (from, from + count - 1))
    };
    diff.lines().filter_map(hunk).collect()
}

/// Names that each stretch of the new lines calls, the longest first and at most TOGETHER of them: the longest stand in the
/// fewest files. A copy of a stretch calls the same.
fn telling<'a>(text: &'a str, new: &[Lines], window: usize) -> Vec<Vec<&'a str>> {
    let all = words(text);
    let on_new = |i: &usize| new.iter().any(|(from, to)| (from..=to).contains(&&all[*i].1));
    let new: Vec<usize> = (0..all.len()).filter(on_new).collect();
    let names = |at: usize, end: usize| {
        let called = new[at..end].iter().filter(|i| called(&all, **i)).map(|i| all[*i].0).filter(|w| w.len() >= TELLING);
        let mut names: Vec<&str> = called.collect::<BTreeSet<_>>().into_iter().collect();
        names.sort_by_key(|w| std::cmp::Reverse(w.len()));
        names.truncate(TOGETHER);
        names
    };
    // A run of `window` words holds three whole quarters of it, wherever it begins.
    let quarter = (window / 4).max(1);
    let begins = (0..new.len()).step_by(quarter).take_while(|at| *at == 0 || at + 3 * quarter <= new.len());
    begins.map(|at| names(at, new.len().min(at + 3 * quarter))).filter(|n| !n.is_empty()).collect()
}

/// The files that hold all but one of the names of some stretch (a copy may have changed one), out of what `git grep -o -z`
/// says: a path, a zero, a name.
fn holders<'a>(said: &'a str, stretches: &[Vec<&str>]) -> Vec<&'a str> {
    let mut held: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (path, name) in said.lines().filter_map(|l| l.split_once('\0')) {
        held.entry(path).or_default().insert(name);
    }
    let holds = |names: &Vec<&str>, has: &BTreeSet<&str>| names.iter().filter(|n| has.contains(**n)).count() >= names.len().max(2) - 1;
    held.into_iter().filter(|(_, has)| stretches.iter().any(|names| holds(names, has))).map(|(path, _)| path).collect()
}

/// Whether `line` of the file `name` is a test's, by the file's name or, in Rust, below its `#[cfg(test)]` module.
fn in_tests(name: &str, text: &str, line: usize) -> bool {
    let mut parts = name.rsplit('/');
    let file = parts.next().unwrap_or(name);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    parts.any(|dir| matches!(dir, "tests" | "test" | "__tests__" | "testdata" | "benches"))
        || stem == "tests"
        || ["test_", "test-"].iter().any(|with| stem.starts_with(with))
        || ["_test", "_tests", "-test", ".test", ".spec"].iter().any(|with| stem.ends_with(with))
        || (name.ends_with(".rs") && line > strip_cfg_test_mod(text).lines().count())
}

/// The runs of `file` that stand elsewhere and were for the most part written now, once for each place in it. Only
/// those that say the same: of the hints for one shape with other names, 3 of 7 were false and one was acted on.
/// And only from three lines on: one long string is no function to share.
fn written(file: &Path, words: usize) -> Result<Vec<Twice>, String> {
    // Build scripts cannot share code across crates cleanly; skip them as both source and target.
    if file.file_name().and_then(|n| n.to_str()) == Some("build.rs") {
        return Ok(Vec::new());
    }
    let root = file.ancestors().skip(1).find(|d| d.join(".git").exists()).ok_or("the file is in no git checkout")?;
    let name = file.strip_prefix(root).ok().and_then(Path::to_str).ok_or("the file's name is no text")?;
    let text = read_utf8(file)?;
    let end = Path::new(name).extension().and_then(|e| e.to_str()).ok_or("the file has no ending that says its language")?;
    let new = if git(root, &["ls-files", "--", name])?.is_empty() {
        vec![(1, usize::MAX)]
    } else {
        changed(&git(root, &["diff", "--no-ext-diff", "--no-color", "-U0", "HEAD", "--", name])?)
    };
    let stretches = telling(&text, &new, words);
    let names: BTreeSet<&str> = stretches.iter().flatten().copied().collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    // Same ending, and nobody's copy from elsewhere: a project marks those as linguist-vendored in its .gitattributes.
    // One pattern for all names, which hold letters, digits and _ only: git tries each `-e` of its own on every line, and 60
    // of them took 66 s of a core where the one takes 2.
    let any = names.iter().copied().collect::<Vec<_>>().join("|");
    let mut ask = vec!["grep", "-o", "-z", "-E", "-e", &any];
    let same_language = format!(":(top,glob)**/*.{end}");
    ask.extend(["--", &same_language, ":(top,exclude,attr:linguist-vendored)", ":(top,exclude)**/build.rs", ":(top,exclude)build.rs"]);
    let said = git(root, &ask)?;
    let is_new = |span: &Span| {
        let lines = (span.from..=span.to).filter(|l| new.iter().any(|(from, to)| (from..=to).contains(&l))).count();
        2 * lines > span.to - span.from
    };
    // A file that is no text holds no copy.
    let rest = holders(&said, &stretches)
        .into_iter()
        .filter(|p| *p != name && Path::new(p).file_name().and_then(|n| n.to_str()) != Some("build.rs"))
        .filter_map(|p| Some((p.to_owned(), read_utf8(&root.join(p)).ok()?)));
    let mut told: Vec<Twice> = Vec::new();
    for t in twice(&[(name.to_owned(), text.clone())], rest, words) {
        // Inside one file either end can be the new one.
        let t = if t.there.path == name && !is_new(&t.here) { Twice { here: t.there, there: t.here, ..t } } else { t };
        let worth = t.exact && t.here.to >= t.here.from + 2 && !in_tests(name, &text, t.here.from);
        if worth && is_new(&t.here) && !told.iter().any(|o| o.here.from <= t.here.to && t.here.from <= o.here.to) {
            told.push(t);
        }
    }
    Ok(told)
}

/// What a note about lines that stand twice says: the lines of the file it is about, and where the others are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub here: (usize, usize),
    pub there: Span,
}

/// What stands between the two places and after them.
const COPY: (&str, &str) = (" stand already at ", ". Next: use that one, or move it where both reach it");

impl Told {
    pub fn words(&self) -> String {
        let (Self { here, there }, (between, after)) = (self, COPY);
        format!("lines {} to {}{between}{} lines {} to {}{after}", here.0, here.1, there.path, there.from, there.to)
    }

    /// Reads back what [`Told::words`] wrote; None for any other note.
    pub fn read(words: &str) -> Option<Self> {
        let lines = |two: &str| two.split_once(" to ").and_then(|(from, to)| Some((from.parse().ok()?, to.parse().ok()?)));
        let (here, there) = words.strip_prefix("lines ")?.strip_suffix(COPY.1)?.split_once(COPY.0)?;
        let (path, at) = there.rsplit_once(" lines ")?;
        let (from, to) = lines(at)?;
        Some(Self { here: lines(here)?, there: Span { path: path.to_owned(), from, to } })
    }
}

fn format_finding(file: &str, t: &Twice) -> String {
    let told = Told { here: (t.here.from, t.here.to), there: t.there.clone() };
    format!("{file}:{}: hint: twin: {}", t.here.from, told.words())
}

const DEFAULT_WHOLE_MIN: usize = 50;
const DEFAULT_CALLS_THRESHOLD: f64 = 0.64;
const CALLS_MIN_WEIGHT: f64 = 12.0;
const CALLS_MAX_DF: usize = 400;
const CALLS_TOP_CANDIDATES: usize = 8;
const INDEX_CACHE_MAGIC: &[u8; 8] = b"TWICE002";
const INDEX_CACHE_NAME: &str = "twice-index-v2.bin";
/// Bump whenever `strip_cfg_test_mod`, `lex_rust`, `fn_body_sig_hashes`, `fn_call_features`, or
/// `extract_functions` changes what records are emitted; written into the cache header so stale
/// per-worktree caches rebuild automatically. Guarded by `extract_schema_version_guards_cached_features`.
const EXTRACT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq)]
enum CliMode {
    Window(usize),
    Rust { whole_min: Option<usize>, calls_threshold: Option<f64> },
}

fn parse_cli(args: &[String]) -> Option<(CliMode, String)> {
    if args.is_empty() {
        return None;
    }
    // Legacy positional form: `fleetd twice WORDS FILE`
    if args.len() == 2 && !args[0].starts_with('-') {
        let words: usize = args[0].parse().ok()?;
        return Some((CliMode::Window(words), args[1].clone()));
    }
    let mut whole_min: Option<usize> = None;
    let mut calls_threshold: Option<f64> = None;
    let mut file: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--whole" => {
                if i + 2 < args.len() {
                    if let Ok(n) = args[i + 1].parse::<usize>() {
                        if n == 0 {
                            return None;
                        }
                        whole_min = Some(n);
                        i += 2;
                        continue;
                    }
                }
                whole_min = Some(DEFAULT_WHOLE_MIN);
                i += 1;
            }
            "--calls" => {
                if i + 2 < args.len() {
                    if let Ok(t) = args[i + 1].parse::<f64>() {
                        if !t.is_finite() || t <= 0.0 || t > 1.0 {
                            return None;
                        }
                        calls_threshold = Some(t);
                        i += 2;
                        continue;
                    }
                }
                calls_threshold = Some(DEFAULT_CALLS_THRESHOLD);
                i += 1;
            }
            flag if flag.starts_with('-') => return None,
            positional => {
                if file.is_some() {
                    return None;
                }
                file = Some(positional.to_string());
                i += 1;
            }
        }
    }
    if whole_min.is_none() && calls_threshold.is_none() {
        return None;
    }
    Some((CliMode::Rust { whole_min, calls_threshold }, file?))
}

/// Source-file filter matching the evaluated replay corpus: non-vendor, non-test, non-bench, non-example `.rs`
/// files, excluding `build.rs` (build scripts cannot share helpers cleanly across crates).
fn ours_rs(rel: &str) -> bool {
    if !rel.ends_with(".rs") {
        return false;
    }
    let path = Path::new(rel);
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name == "build.rs" || name == "tests.rs" || name.ends_with("_tests.rs") || name.ends_with("_test.rs") {
            return false;
        }
    }
    for comp in path.components() {
        if let Some(part) = comp.as_os_str().to_str() {
            if matches!(part, "vendor" | "tests" | "benches" | "examples") {
                return false;
            }
        }
    }
    true
}

/// Truncate a Rust file at the first `#[cfg(test)]` `mod <name> {` block so inline test modules are skipped.
fn strip_cfg_test_mod(text: &str) -> &str {
    let bytes = text.as_bytes();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let line_end = bytes[offset..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| offset + i);
        let line = &text[offset..line_end];
        if line.trim() == "#[cfg(test)]" {
            // Scan subsequent attribute / blank lines for `(pub[(...)])? mod <ident> {`.
            let mut cur = (line_end + 1).min(bytes.len());
            while cur < bytes.len() {
                let end = bytes[cur..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| cur + i);
                let next = text[cur..end].trim();
                if next.is_empty() || next.starts_with("#[") {
                    cur = (end + 1).min(bytes.len());
                    continue;
                }
                let after_pub = if let Some(rest) = next.strip_prefix("pub") {
                    let rest = rest.trim_start();
                    if let Some(in_paren) = rest.strip_prefix('(') {
                        in_paren.split_once(')').map(|(_, r)| r.trim_start()).unwrap_or(rest)
                    } else if next.starts_with("pub ") {
                        rest
                    } else {
                        next
                    }
                } else {
                    next
                };
                if let Some(after_mod) = after_pub.strip_prefix("mod ") {
                    let ident_len = after_mod.bytes().take_while(|b| b.is_ascii_alphanumeric() || *b == b'_').count();
                    let rest = after_mod[ident_len..].trim_start();
                    if ident_len > 0 && rest.starts_with('{') {
                        return &text[..offset];
                    }
                }
                break;
            }
        }
        offset = (line_end + 1).min(bytes.len());
    }
    text
}

struct Tok<'a> {
    text: &'a str,
    start: usize,
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_lower_ident(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && (b[0].is_ascii_lowercase() || b[0] == b'_') && b[1..].iter().all(|&c| is_ident_cont(c))
}

fn is_rust_keyword(s: &str) -> bool {
    matches!(
        s,
        "fn" | "let"
            | "mut"
            | "if"
            | "else"
            | "match"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "break"
            | "continue"
            | "in"
            | "as"
            | "ref"
            | "move"
            | "impl"
            | "struct"
            | "enum"
            | "pub"
            | "use"
            | "mod"
            | "const"
            | "static"
            | "where"
            | "dyn"
            | "async"
            | "await"
            | "unsafe"
            | "true"
            | "false"
            | "self"
            | "super"
            | "crate"
            | "type"
            | "trait"
            | "extern"
    )
}

/// Fast single-pass Rust tokenizer skipping line and block comments while keeping literals, lifetimes,
/// identifiers, numbers, `::`/`->`/`=>`, and single-character punctuation.
fn lex_rust(text: &str) -> Vec<Tok<'_>> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n / 6);
    let mut i = 0;
    while i < n {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment.
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment (supports Rust nesting).
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let start = i;
        // Raw string literal: r"...", r#"..."#, br"...", br#"..."#.
        let raw_prefix = if b == b'r' {
            Some(i + 1)
        } else if b == b'b' && i + 1 < n && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_prefix {
            let mut hashes = 0usize;
            while j < n && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && bytes[j] == b'"' {
                j += 1;
                while j < n {
                    if bytes[j] == b'"' {
                        let mut k = j + 1;
                        let mut matched = 0;
                        while k < n && matched < hashes && bytes[k] == b'#' {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            j = k;
                            break;
                        }
                    }
                    j += 1;
                }
                i = j;
                out.push(Tok { text: &text[start..i], start });
                continue;
            }
        }
        // Normal string literal or byte string literal.
        if b == b'"' || (b == b'b' && i + 1 < n && bytes[i + 1] == b'"') {
            i += if b == b'b' { 2 } else { 1 };
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push(Tok { text: &text[start..i], start });
            continue;
        }
        // Byte char literal b'...'.
        if b == b'b' && i + 1 < n && bytes[i + 1] == b'\'' {
            i += 2;
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 2;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push(Tok { text: &text[start..i], start });
            continue;
        }
        // Char literal vs lifetime.
        if b == b'\'' {
            let mut j = i + 1;
            if j < n && bytes[j] == b'\\' {
                j += 1;
                if j < n && bytes[j] == b'u' && j + 1 < n && bytes[j + 1] == b'{' {
                    while j < n && bytes[j] != b'}' {
                        j += 1;
                    }
                    if j < n {
                        j += 1;
                    }
                } else if j < n && bytes[j] == b'x' {
                    j = (j + 3).min(n);
                } else if j < n {
                    j += 1;
                }
                if j < n && bytes[j] == b'\'' {
                    i = j + 1;
                    out.push(Tok { text: &text[start..i], start });
                    continue;
                }
            } else if j < n {
                let ch_len = text[j..].chars().next().map_or(1, char::len_utf8);
                if j + ch_len < n && bytes[j + ch_len] == b'\'' {
                    i = j + ch_len + 1;
                    out.push(Tok { text: &text[start..i], start });
                    continue;
                }
                if is_ident_start(bytes[j]) {
                    j += 1;
                    while j < n && is_ident_cont(bytes[j]) {
                        j += 1;
                    }
                    i = j;
                    out.push(Tok { text: &text[start..i], start });
                    continue;
                }
            }
            i += 1;
            out.push(Tok { text: &text[start..i], start });
            continue;
        }
        // Identifier or keyword.
        if is_ident_start(b) {
            i += 1;
            while i < n && is_ident_cont(bytes[i]) {
                i += 1;
            }
            out.push(Tok { text: &text[start..i], start });
            continue;
        }
        // Number literal.
        if b.is_ascii_digit() {
            i += 1;
            while i < n && is_ident_cont(bytes[i]) {
                i += 1;
            }
            if i + 1 < n && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 2;
                while i < n && is_ident_cont(bytes[i]) {
                    i += 1;
                }
            }
            out.push(Tok { text: &text[start..i], start });
            continue;
        }
        // Multi-byte Rust punctuators.
        if i + 1 < n {
            let pair = &bytes[i..i + 2];
            if pair == b"::" || pair == b"->" || pair == b"=>" {
                i += 2;
                out.push(Tok { text: &text[start..i], start });
                continue;
            }
        }
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
        out.push(Tok { text: &text[start..i], start });
    }
    out
}

fn hash64_blake3(parts: &[&[u8]]) -> u64 {
    let mut h = fleetd_infra::crypto::Blake3Running::new();
    for p in parts {
        h.update(p);
    }
    h.finalize_u64_le()
}

fn fn_body_sig_hashes(toks: &[Tok<'_>], sig_start: usize, brace_open: usize, brace_close: usize) -> (u64, u64) {
    let mut ids: HashMap<&str, u32> = HashMap::new();
    for x in sig_start..brace_open {
        let t = toks[x].text;
        if is_lower_ident(t) && !is_rust_keyword(t) && toks.get(x + 1).is_some_and(|q| q.text == ":") {
            let next_id = ids.len() as u32;
            ids.entry(t).or_insert(next_id);
        }
    }
    let mut body_hasher = fleetd_infra::crypto::Blake3Running::new();
    let mut id_buf = [0u8; 16];
    for x in (brace_open + 1)..brace_close {
        let t = toks[x].text;
        let normalized: &[u8] = if !is_lower_ident(t) || is_rust_keyword(t) {
            t.as_bytes()
        } else {
            let p = toks[x - 1].text;
            let q = toks[x + 1].text;
            if p == "." || p == "::" || q == "(" || q == "!" || q == "::" {
                if let Some(&id) = ids.get(t) {
                    if p != "." && p != "::" && q == "(" {
                        let s = write_id(&mut id_buf, id);
                        s
                    } else {
                        t.as_bytes()
                    }
                } else {
                    t.as_bytes()
                }
            } else if q == ":" && (!matches!(p, "let" | "mut" | "|" | ",") || (p == "," && !ids.contains_key(t))) {
                t.as_bytes()
            } else {
                let next_id = ids.len() as u32;
                let id = *ids.entry(t).or_insert(next_id);
                write_id(&mut id_buf, id)
            }
        };
        body_hasher.update(normalized);
        body_hasher.update(&[0xff]);
    }
    let mut sig_hasher = fleetd_infra::crypto::Blake3Running::new();
    for tok in &toks[sig_start..brace_open] {
        let t = tok.text;
        if let Some(&id) = ids.get(t) {
            sig_hasher.update(write_id(&mut id_buf, id));
        } else {
            sig_hasher.update(t.as_bytes());
        }
        sig_hasher.update(&[0xff]);
    }
    let bh = body_hasher.finalize_u64_le();
    let sh = sig_hasher.finalize_u64_le();
    (bh, sh)
}

fn write_id(buf: &mut [u8; 16], id: u32) -> &[u8] {
    buf[0] = b'#';
    let mut n = id;
    let mut tmp = [0u8; 10];
    let mut len = 0;
    if n == 0 {
        tmp[0] = b'0';
        len = 1;
    } else {
        while n > 0 {
            tmp[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
    }
    for k in 0..len {
        buf[1 + k] = tmp[len - 1 - k];
    }
    &buf[..1 + len]
}

fn is_ident_tok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && is_ident_start(b[0]) && b[1..].iter().all(|&c| is_ident_cont(c))
}

fn count_escaped_chars(inner: &str) -> usize {
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else {
            i += 1;
        }
        count += 1;
    }
    count
}

/// Extract KEY (b) feature hashes matching `calls.py`:
/// 1. Called names (`foo` and `mod::foo` for qualified calls/macros inside body)
/// 2. String literals of 4..=40 chars inside body (`."..."`)
/// 3. Non-method field accesses of >= 4 chars inside body (`.field`)
/// 4. UpperCamel type/enum identifiers of >= 5 chars across signature + body (`T:TypeName`)
fn fn_call_features(toks: &[Tok<'_>], sig_start: usize, brace_open: usize, brace_close: usize) -> Vec<u64> {
    let mut feats: Vec<u64> = Vec::new();
    // 1–3: body tokens strictly inside `{ ... }`.
    let body = &toks[(brace_open + 1)..brace_close];
    for (idx, tok) in body.iter().enumerate() {
        let t = tok.text;
        // Calls / macros: `ident(` or `ident!(` preceded by optional `path::`.
        if t == "(" && idx > 0 {
            let name_idx = if body[idx - 1].text == "!" {
                if idx >= 2 { idx - 2 } else { continue }
            } else {
                idx - 1
            };
            let leaf = body[name_idx].text;
            if is_ident_tok(leaf) {
                feats.push(hash64_blake3(&[b"C:", leaf.as_bytes()]));
                if name_idx >= 2 && body[name_idx - 1].text == "::" && is_ident_tok(body[name_idx - 2].text) {
                    feats.push(hash64_blake3(&[b"C:", body[name_idx - 2].text.as_bytes(), b"::", leaf.as_bytes()]));
                }
            }
        }
        // String literals of 4..=40 logical chars (excluding raw strings / byte strings to match `STR`).
        if t.len() >= 6 && t.starts_with('"') && t.ends_with('"') {
            let inner = &t[1..t.len() - 1];
            let n = count_escaped_chars(inner);
            if (4..=40).contains(&n) {
                feats.push(hash64_blake3(&[b"S:", inner.as_bytes()]));
            }
        }
        // Field accesses `.field` (lowercase/underscore, len >= 4, NOT followed by `(`).
        if t == "." && idx + 1 < body.len() {
            let field = body[idx + 1].text;
            if field.len() >= 4 && is_lower_ident(field) && body.get(idx + 2).is_none_or(|q| q.text != "(") {
                feats.push(hash64_blake3(&[b"F:", field.as_bytes()]));
            }
        }
    }
    // 4: UpperCamel type identifiers of >= 5 chars across signature + body (`r'\b[A-Z]\w{4,}'`).
    for tok in &toks[sig_start..brace_close] {
        let b = tok.text.as_bytes();
        if b.len() >= 5 && b[0].is_ascii_uppercase() && b[1..].iter().all(|&c| is_ident_cont(c)) {
            feats.push(hash64_blake3(&[b"T:", b]));
        }
    }
    feats.sort_unstable();
    feats.dedup();
    feats
}

fn has_test_attr(near: &str) -> bool {
    let bytes = near.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'#' && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && (is_ident_cont(bytes[j]) || bytes[j] == b':') {
                j += 1;
            }
            let attr = &near[start..j];
            if attr == "test" || attr.ends_with("::test") {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[derive(Clone)]
struct FnRecord {
    name: String,
    line: u32,
    words: u32,
    body_hash: u64,
    sig_hash: u64,
    feats: Vec<u64>,
}

fn extract_functions(text: &str, min_words: usize) -> Vec<FnRecord> {
    let text = strip_cfg_test_mod(text);
    let toks = lex_rust(text);
    let n = toks.len();
    if n < 4 {
        return Vec::new();
    }
    let nl: Vec<usize> = text.bytes().enumerate().filter_map(|(idx, b)| (b == b'\n').then_some(idx)).collect();
    let close = |start: usize| -> usize {
        let mut d = 0usize;
        let mut j = start;
        while j < n {
            match toks[j].text {
                "{" => d += 1,
                "}" => {
                    d = d.saturating_sub(1);
                    if d == 0 {
                        return j;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        n - 1
    };
    let mut out = Vec::new();
    let mut traits: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 2 < n {
        if toks[i].text == "impl" && (i == 0 || matches!(toks[i - 1].text, "}" | ";" | "]" | "unsafe" | "{")) {
            let mut j = i;
            while j < n && !matches!(toks[j].text, "{" | ";") {
                j += 1;
            }
            if j < n && toks[j].text == "{" && (i..j).any(|k| toks[k].text == "for" && toks.get(k + 1).is_some_and(|q| q.text != "<")) {
                traits.push((i, close(j)));
            }
        }
        if toks[i].text == "fn" && is_ident_tok(toks[i + 1].text) {
            let mut j = i + 2;
            let mut d = 0usize;
            while j < n && !(d == 0 && matches!(toks[j].text, "{" | ";")) {
                match toks[j].text {
                    "(" | "[" => d += 1,
                    ")" | "]" => d = d.saturating_sub(1),
                    _ => {}
                }
                j += 1;
            }
            if j < n && toks[j].text == "{" {
                let k = close(j);
                let in_trait = traits.iter().any(|&(s, e)| i >= s && i <= e);
                let byte_start = toks[i].start;
                let mut near_lo = byte_start.saturating_sub(200);
                while near_lo > 0 && !text.is_char_boundary(near_lo) {
                    near_lo -= 1;
                }
                let near = text[near_lo..byte_start].rsplit('}').next().unwrap_or("");
                let word_count = k.saturating_sub(j + 1);
                if !in_trait && !has_test_attr(near) && word_count >= min_words {
                    let line = (nl.partition_point(|&pos| pos < byte_start) + 1) as u32;
                    let (body_hash, sig_hash) = fn_body_sig_hashes(&toks, i + 2, j, k);
                    let feats = fn_call_features(&toks, i + 2, j, k);
                    out.push(FnRecord {
                        name: toks[i + 1].text.to_string(),
                        line,
                        words: word_count as u32,
                        body_hash,
                        sig_hash,
                        feats,
                    });
                }
            }
        }
        i += 1;
    }
    out
}

#[derive(Clone)]
struct CachedFile {
    mtime_sec: i64,
    mtime_nsec: u32,
    file_len: u64,
    fns: Vec<FnRecord>,
}

/// own-stamp: an (mtime, uid, len) cache key for the twice check, not an identity
/// Left as it is on purpose: this is a mtime-and-length cache key for parsed function records,
/// not a file-identity stamp — dev, ino and ctime are deliberately not carried.
fn file_stamp(path: &Path) -> Option<(i64, u32, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let dur = match mtime.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            (-(d.as_secs() as i64), d.subsec_nanos())
        }
    };
    Some((dur.0, dur.1, meta.len()))
}

fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let raw = read_utf8(&dot_git).ok()?;
    let rel = raw.lines().next()?.strip_prefix("gitdir:")?.trim();
    let p = PathBuf::from(rel);
    Some(if p.is_absolute() { p } else { root.join(p) })
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
    let slice = buf.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let slice = buf.get(*pos..*pos + 8)?;
    *pos += 8;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

fn read_i64(buf: &[u8], pos: &mut usize) -> Option<i64> {
    let slice = buf.get(*pos..*pos + 8)?;
    *pos += 8;
    Some(i64::from_le_bytes(slice.try_into().ok()?))
}

fn load_index_cache(path: &Path, expected_min_words: usize) -> HashMap<String, CachedFile> {
    let Ok(buf) = fleetd_infra::fs::read_regular(path) else { return HashMap::new() };
    if buf.len() < 20 || &buf[..8] != INDEX_CACHE_MAGIC {
        return HashMap::new();
    }
    let mut pos = 8;
    let Some(schema_v) = read_u32(&buf, &mut pos) else { return HashMap::new() };
    if schema_v != EXTRACT_SCHEMA_VERSION {
        return HashMap::new();
    }
    let Some(min_w) = read_u32(&buf, &mut pos) else { return HashMap::new() };
    if min_w as usize != expected_min_words {
        return HashMap::new();
    }
    let Some(file_count) = read_u32(&buf, &mut pos) else { return HashMap::new() };
    let mut map = HashMap::with_capacity((file_count as usize).min(16_384));
    for _ in 0..file_count {
        let Some(plen) = read_u32(&buf, &mut pos) else { return HashMap::new() };
        let Some(pbytes) = buf.get(pos..pos + plen as usize) else { return HashMap::new() };
        pos += plen as usize;
        let Ok(rel) = std::str::from_utf8(pbytes) else { return HashMap::new() };
        let (Some(mtime_sec), Some(mtime_nsec), Some(file_len), Some(fn_count)) = (
            read_i64(&buf, &mut pos),
            read_u32(&buf, &mut pos),
            read_u64(&buf, &mut pos),
            read_u32(&buf, &mut pos),
        ) else {
            return HashMap::new();
        };
        let mut fns = Vec::with_capacity((fn_count as usize).min(1024));
        for _ in 0..fn_count {
            let Some(nlen) = read_u32(&buf, &mut pos) else { return HashMap::new() };
            let Some(nbytes) = buf.get(pos..pos + nlen as usize) else { return HashMap::new() };
            pos += nlen as usize;
            let Ok(name) = std::str::from_utf8(nbytes) else { return HashMap::new() };
            let (Some(line), Some(words), Some(body_hash), Some(sig_hash), Some(feat_count)) = (
                read_u32(&buf, &mut pos),
                read_u32(&buf, &mut pos),
                read_u64(&buf, &mut pos),
                read_u64(&buf, &mut pos),
                read_u32(&buf, &mut pos),
            ) else {
                return HashMap::new();
            };
            let mut feats = Vec::with_capacity((feat_count as usize).min(4096));
            for _ in 0..feat_count {
                let Some(f) = read_u64(&buf, &mut pos) else { return HashMap::new() };
                feats.push(f);
            }
            fns.push(FnRecord { name: name.to_string(), line, words, body_hash, sig_hash, feats });
        }
        map.insert(rel.to_string(), CachedFile { mtime_sec, mtime_nsec, file_len, fns });
    }
    map
}

fn save_index_cache(path: &Path, min_words: usize, entries: &[(String, CachedFile)]) {
    let mut buf = Vec::with_capacity(entries.len() * 256);
    buf.extend_from_slice(INDEX_CACHE_MAGIC);
    buf.extend_from_slice(&EXTRACT_SCHEMA_VERSION.to_le_bytes());
    buf.extend_from_slice(&(min_words as u32).to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (rel, cf) in entries {
        let pb = rel.as_bytes();
        buf.extend_from_slice(&(pb.len() as u32).to_le_bytes());
        buf.extend_from_slice(pb);
        buf.extend_from_slice(&cf.mtime_sec.to_le_bytes());
        buf.extend_from_slice(&cf.mtime_nsec.to_le_bytes());
        buf.extend_from_slice(&cf.file_len.to_le_bytes());
        buf.extend_from_slice(&(cf.fns.len() as u32).to_le_bytes());
        for f in &cf.fns {
            let nb = f.name.as_bytes();
            buf.extend_from_slice(&(nb.len() as u32).to_le_bytes());
            buf.extend_from_slice(nb);
            buf.extend_from_slice(&f.line.to_le_bytes());
            buf.extend_from_slice(&f.words.to_le_bytes());
            buf.extend_from_slice(&f.body_hash.to_le_bytes());
            buf.extend_from_slice(&f.sig_hash.to_le_bytes());
            buf.extend_from_slice(&(f.feats.len() as u32).to_le_bytes());
            for &feat in &f.feats {
                buf.extend_from_slice(&feat.to_le_bytes());
            }
        }
    }
    let _ = fleetd_infra::fs::replace_unsynced(path, &buf, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}

fn load_tree_functions(root: &Path, min_words: usize) -> Result<Vec<(String, Vec<FnRecord>)>, String> {
    let raw = git(root, &["ls-files", "-z", "--", "*.rs", ":(top,exclude,attr:linguist-vendored)"])?;
    let paths: Vec<String> = raw
        .split('\0')
        .filter(|p| !p.is_empty() && ours_rs(p))
        .map(str::to_string)
        .collect();
    let cache_path = resolve_git_dir(root).map(|d| d.join(INDEX_CACHE_NAME));
    let mut cache = cache_path
        .as_deref()
        .map(|p| load_index_cache(p, min_words))
        .unwrap_or_default();
    let prev_len = cache.len();
    let mut ready: Vec<(String, CachedFile)> = Vec::with_capacity(paths.len());
    let mut stale: Vec<(String, i64, u32, u64)> = Vec::new();
    for rel in paths {
        let Some((ms, mn, fl)) = file_stamp(&root.join(&rel)) else { continue };
        if let Some(hit) = cache.remove(&rel) {
            if hit.mtime_sec == ms && hit.mtime_nsec == mn && hit.file_len == fl {
                ready.push((rel, hit));
                continue;
            }
        }
        stale.push((rel, ms, mn, fl));
    }
    let dirty = !stale.is_empty() || ready.len() != prev_len;
    if stale.len() >= 16 {
        let threads = std::thread::available_parallelism().map_or(1, usize::from).min(4);
        let chunk_size = stale.len().div_ceil(threads);
        let parsed: Vec<Vec<(String, CachedFile)>> = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for chunk in stale.chunks(chunk_size) {
                handles.push(s.spawn(move || {
                    let mut local = Vec::with_capacity(chunk.len());
                    for (rel, ms, mn, fl) in chunk {
                        if let Ok(text) = read_utf8(&root.join(rel)) {
                            let fns = extract_functions(&text, min_words);
                            local.push((rel.clone(), CachedFile { mtime_sec: *ms, mtime_nsec: *mn, file_len: *fl, fns }));
                        }
                    }
                    local
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        for part in parsed {
            ready.extend(part);
        }
    } else {
        for (rel, ms, mn, fl) in stale {
            if let Ok(text) = read_utf8(&root.join(&rel)) {
                let fns = extract_functions(&text, min_words);
                ready.push((rel, CachedFile { mtime_sec: ms, mtime_nsec: mn, file_len: fl, fns }));
            }
        }
    }
    if dirty {
        if let Some(ref cp) = cache_path {
            save_index_cache(cp, min_words, &ready);
        }
    }
    Ok(ready.into_iter().map(|(p, cf)| (p, cf.fns)).collect())
}

fn crate_of(rel: &str) -> &str {
    let mut parts = rel.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("rust"), Some("crates"), Some(krate)) => krate,
        (Some(first), _, _) => first,
        _ => "",
    }
}

/// Whole-function exact-shape (`--whole`) and/or IDF-weighted call/feature (`--calls`) twin detection for a Rust file.
fn rust_twins(file: &Path, whole_min: Option<usize>, calls_threshold: Option<f64>) -> Result<Vec<String>, String> {
    if file.file_name().and_then(|n| n.to_str()) == Some("build.rs") {
        return Ok(Vec::new());
    }
    let root = file.ancestors().skip(1).find(|d| d.join(".git").exists()).ok_or("the file is in no git checkout")?;
    let rel = file.strip_prefix(root).ok().and_then(Path::to_str).ok_or("the file's name is no text")?;
    if !ours_rs(rel) {
        return Ok(Vec::new());
    }
    let text = read_utf8(file)?;
    let min_words = match (whole_min, calls_threshold) {
        (Some(w), Some(_)) => w.min(DEFAULT_WHOLE_MIN),
        (Some(w), None) => w,
        (None, Some(_)) => DEFAULT_WHOLE_MIN,
        (None, None) => return Ok(Vec::new()),
    };
    let current_fns = extract_functions(&text, min_words);
    if current_fns.is_empty() {
        return Ok(Vec::new());
    }
    // Compare against HEAD version of `rel` (untracked file => empty HEAD set).
    let head_fns = match git(root, &["show", &format!("HEAD:{rel}")]) {
        Ok(old_text) => extract_functions(&old_text, min_words),
        Err(_) => Vec::new(),
    };
    let head_body_hashes: BTreeSet<u64> = head_fns.iter().map(|f| f.body_hash).collect();
    let head_names: BTreeSet<&str> = head_fns.iter().map(|f| f.name.as_str()).collect();

    let whole_targets: Vec<&FnRecord> = match whole_min {
        Some(wmin) => current_fns
            .iter()
            .filter(|f| (f.words as usize) >= wmin && !head_body_hashes.contains(&f.body_hash))
            .collect(),
        None => Vec::new(),
    };
    let calls_targets: Vec<&FnRecord> = if calls_threshold.is_some() {
        current_fns
            .iter()
            .filter(|f| (f.words as usize) >= DEFAULT_WHOLE_MIN && !head_names.contains(f.name.as_str()))
            .collect()
    } else {
        Vec::new()
    };
    if whole_targets.is_empty() && calls_targets.is_empty() {
        return Ok(Vec::new());
    }

    let tree = load_tree_functions(root, min_words)?;
    let display_file = file.to_string_lossy();
    let my_crate = crate_of(rel);
    let mut lines_out: Vec<String> = Vec::new();
    let mut matched_lines: BTreeSet<u32> = BTreeSet::new();

    // 1. Whole-function exact-shape matches (`replay.py`).
    if let Some(wmin) = whole_min {
        if !whole_targets.is_empty() {
            let mut by_body: HashMap<u64, Vec<(&str, &FnRecord)>> = HashMap::new();
            for (path, fns) in &tree {
                if path == rel {
                    continue;
                }
                for g in fns {
                    if (g.words as usize) >= wmin {
                        by_body.entry(g.body_hash).or_default().push((path.as_str(), g));
                    }
                }
            }
            for f in &whole_targets {
                let Some(cands) = by_body.get(&f.body_hash) else { continue };
                let Some(&(at_path, g)) = cands.iter().min_by_key(|(p, g)| {
                    (crate_of(p) != my_crate, g.sig_hash != f.sig_hash, *p, g.line)
                }) else {
                    continue;
                };
                let sig_note = if g.sig_hash == f.sig_hash { ", same body" } else { ", same body, other signature" };
                lines_out.push(format!(
                    "{display_file}:{}: hint: twin: {} stands already{sig_note}: {at_path}:{}. Next: use that one, or move it where both reach it",
                    f.line, g.name, g.line
                ));
                matched_lines.insert(f.line);
            }
        }
    }

    // 2. KEY (b) IDF-weighted call/type/field/string similarity (`calls.py`).
    if let Some(threshold) = calls_threshold {
        let remaining: Vec<&FnRecord> = calls_targets
            .into_iter()
            .filter(|f| !matched_lines.contains(&f.line))
            .collect();
        if !remaining.is_empty() {
            let mut inv: HashMap<u64, Vec<(usize, usize)>> = HashMap::new();
            let mut total_fns = 0usize;
            for (fi, (path, fns)) in tree.iter().enumerate() {
                if path == rel {
                    continue;
                }
                for (gi, g) in fns.iter().enumerate() {
                    if (g.words as usize) < DEFAULT_WHOLE_MIN {
                        continue;
                    }
                    total_fns += 1;
                    for &feat in &g.feats {
                        inv.entry(feat).or_default().push((fi, gi));
                    }
                }
            }
            if total_fns > 0 {
                let n_plus_1 = (total_fns + 1) as f64;
                let idf = |feat: u64| -> f64 {
                    let df = inv.get(&feat).map_or(0, Vec::len);
                    (n_plus_1 / (1 + df) as f64).ln()
                };
                for f in remaining {
                    let mut tot = 0.0f64;
                    let mut shared: HashMap<(usize, usize), f64> = HashMap::new();
                    for &feat in &f.feats {
                        let w = idf(feat);
                        tot += w;
                        if let Some(postings) = inv.get(&feat) {
                            if postings.len() < CALLS_MAX_DF {
                                for &gid in postings {
                                    *shared.entry(gid).or_insert(0.0) += w;
                                }
                            }
                        }
                    }
                    if tot < CALLS_MIN_WEIGHT || shared.is_empty() {
                        continue;
                    }
                    let mut top: Vec<((usize, usize), f64)> = shared.into_iter().collect();
                    top.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
                    top.truncate(CALLS_TOP_CANDIDATES);
                    let mut best: Option<(f64, usize, usize)> = None;
                    for ((fi, gi), v) in top {
                        let g = &tree[fi].1[gi];
                        let other: f64 = g.feats.iter().map(|&x| idf(x)).sum();
                        let denom = tot + other - v;
                        let alike = if denom > 0.0 { v / denom } else { 0.0 };
                        if best.is_none_or(|(b, _, _)| alike > b) {
                            best = Some((alike, fi, gi));
                        }
                    }
                    if let Some((alike, fi, gi)) = best {
                        if alike >= threshold {
                            let at_path = &tree[fi].0;
                            let g = &tree[fi].1[gi];
                            let pct = (alike * 100.0).round() as u32;
                            lines_out.push(format!(
                                "{display_file}:{}: hint: twin: {} does much of this ({pct}% alike): {at_path}:{}. Next: reuse that one, or move it where both reach it",
                                f.line, g.name, g.line
                            ));
                        }
                    }
                }
            }
        }
    }

    Ok(lines_out)
}

/// `fleetd twice WORDS FILE` or `fleetd twice [--whole [MIN]] [--calls [THRESH]] FILE`:
/// a note for whoever wrote it, one line per copy as `file:line: hint: twin: ...`; it refuses nothing.
pub fn cli(args: &[String]) -> i32 {
    let Some((mode, file)) = parse_cli(args) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let result = match mode {
        CliMode::Window(words) => written(Path::new(&file), words)
            .map(|told| told.iter().take(SHOWN).map(|t| format_finding(&file, t)).collect()),
        CliMode::Rust { whole_min, calls_threshold } => rust_twins(Path::new(&file), whole_min, calls_threshold),
    };
    match result {
        Ok(lines) => {
            for line in lines.into_iter().take(SHOWN) {
                println!("{line}");
            }
            0
        }
        Err(why) => {
            eprintln!("not checked: {why}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_expected_prefix(file: &str, line: usize) -> String {
        format!("{file}:{line}: hint: twin: ")
    }

    fn git_init_commit(dir: &Path, files: &[(&str, &str)]) {
        let _ = std::fs::remove_dir_all(dir);
        for (rel, body) in files {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
        }
        for args in [
            &["init", "-q"][..],
            &["add", "-A"][..],
            &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "base"][..],
        ] {
            let st = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        }
    }

    /// danger: false-green: without this guard, `fleetd twice` could drift off `FILE:LINE: hint: twin:` or spam `build.rs`.
    #[test]
    fn cli_line_uses_plain_hint_twin_format() {
        let dir = std::env::temp_dir().join(format!("g5-twice-hint-test-{}", std::process::id()));
        let body = "pub fn compute_total(items: &[u64]) -> u64 {\n    let mut total = items.iter().copied().fold(0u64, |acc, item| acc.saturating_add(item.wrapping_mul(3)));\n    total.saturating_add(items.len() as u64).note(\"sum\")\n}\n";
        git_init_commit(&dir, &[("existing.rs", body)]);
        let fresh = dir.join("fresh.rs");
        std::fs::write(&fresh, body).unwrap();
        let found = written(&fresh, 15).expect("written detects twin");
        assert_eq!(found.len(), 1, "{found:?}");
        let line = format_finding(fresh.to_str().unwrap(), &found[0]);
        assert!(
            line.starts_with(&format_expected_prefix(fresh.to_str().unwrap(), found[0].here.from)),
            "twice must emit FILE:LINE: hint: twin: ..., got: {line}"
        );
        assert!(line.contains("lines 1 to 4 stand already at existing.rs lines 1 to 4. Next: use that one"), "{line}");
        let told = Told::read(line.split_once("twin: ").unwrap().1).expect("the note reads back");
        assert_eq!(told.here, (1, 4), "{told:?}");
        // One line each: what the copy writes otherwise, the file it is in, and what the note says of it, if anything.
        for (was, is, name, says) in [
            ("items", "rows", "renamed.rs", "stand already at existing.rs"),
            ("-> u64", "-> u32", "typed.rs", ""),
            ("\"sum\"", "\"all\"", "worded.rs", ""),
            ("\n    ", " ", "one_line.rs", ""),
            ("items", "rows", "renamed_test.rs", ""),
        ] {
            let copy = dir.join(name);
            std::fs::write(&copy, body.replace(was, is)).unwrap();
            let lines: Vec<String> = written(&copy, 15).unwrap().iter().map(|t| format_finding(name, t)).collect();
            assert_eq!(lines.len(), usize::from(!says.is_empty()), "{name}: {lines:?}");
            assert!(lines.iter().all(|line| line.contains(says)), "{name}: {lines:?}");
        }
        let build_rs = dir.join("build.rs");
        std::fs::write(&build_rs, body).unwrap();
        assert!(written(&build_rs, 15).expect("build.rs checks cleanly").is_empty(), "build.rs must emit no duplicate hint");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: `meant` must not desync string state on Rust raw strings, backslash runs, inline
    /// comments, Go backtick strings, Python line continuations or triple quotes, nor treat escaped char literals
    /// (`'\n'` vs `'\t'`) or differing raw-string JSON payloads as exact copies.
    #[test]
    fn meant_handles_raw_strings_escapes_char_literals_triple_quotes_and_comments() {
        let exact_of = |path: &str, a: &str, b: &str| -> bool {
            let found = twice(&[(path.to_string(), a.to_string())], [(format!("other_{path}"), b.to_string())], 12);
            assert!(!found.is_empty(), "{path}: expected a twin match between:\n{a}\n---\n{b}");
            found[0].exact
        };

        // 1. Rust raw string containing an odd quote & backslashes (like `calibrate/scan.rs:53`) must not invert
        //    string state for renamed-local copies below it.
        let rs_prefix = "const RE: &str = r#\"(?:password|token)[\"'\\\\]*\\s*=\"#;\n";
        let rs_a = format!("{rs_prefix}fn f(items: &[u64]) -> u64 {{ let mut acc = items.iter().copied().sum::<u64>(); acc.saturating_add(items.len() as u64) }}\n");
        let rs_b = format!("{rs_prefix}fn g(rows: &[u64]) -> u64 {{ let mut tot = rows.iter().copied().sum::<u64>(); tot.saturating_add(rows.len() as u64) }}\n");
        assert!(exact_of("scan.rs", &rs_a, &rs_b), "raw string with inner quote must not poison renamed copy below");

        // 2. Rust raw string JSON with different values must NOT be exact.
        let json_a = "fn make(items: &[u64]) -> (&'static str, usize) { let n = items.iter().count().saturating_add(1); (r#\"{\"key\":\"alpha\"}\"#, n) }\n";
        let json_b = "fn make(items: &[u64]) -> (&'static str, usize) { let n = items.iter().count().saturating_add(1); (r#\"{\"key\":\"beta\"}\"#, n) }\n";
        assert!(!exact_of("json.rs", json_a, json_b), "differing text inside r#\"...\"# must be shape-only, not exact");

        // 3. Rust escaped char literals (`'\n'` vs `'\t'`) must NOT be exact.
        let ch_a = "fn parts(text: &str) -> Vec<String> { text.split('\\n').map(str::trim).map(str::to_string).collect() }\n";
        let ch_b = "fn parts(text: &str) -> Vec<String> { text.split('\\t').map(str::trim).map(str::to_string).collect() }\n";
        assert!(!exact_of("ch.rs", ch_a, ch_b), "split('\\n') vs split('\\t') must not be exact");

        // 4. Three backslashes before a quote (`\\\"`) and inline comment with unpaired quote must not desync state.
        let esc_a = "fn p(items: &[u64]) -> u64 { let _s = \"\\\\\\\"\"; // \"unclosed\n let mut acc = items.iter().copied().sum::<u64>(); acc.saturating_add(1) }\n";
        let esc_b = "fn q(rows: &[u64]) -> u64 { let _t = \"\\\\\\\"\"; // \"unclosed\n let mut tot = rows.iter().copied().sum::<u64>(); tot.saturating_add(1) }\n";
        assert!(exact_of("esc.rs", esc_a, esc_b), "triple backslash and inline comment quote must not poison state");

        // 5. Python line continuation before a string and multi-line triple-quoted single-quote string.
        let py_cont_a = "def f(items):\n    msg = \\\n        \"alpha\"\n    total = sum(items)\n    return format_row(msg, total, len(items))\n";
        let py_cont_b = "def g(rows):\n    msg = \\\n        \"beta\"\n    total = sum(rows)\n    return format_row(msg, total, len(rows))\n";
        assert!(!exact_of("cont.py", py_cont_a, py_cont_b), "Python line-continued string diff must not be exact");
        let py_cont_same = "def g(rows):\n    label = \\\n        \"alpha\"\n    count = sum(rows)\n    return format_row(label, count, len(rows))\n";
        assert!(exact_of("cont.py", py_cont_a, py_cont_same), "Python line-continued renamed copy must stay exact");

        let py_tri_a = "def f(items):\n    doc = '''first\n    alpha'''\n    return render_doc(doc, len(items), sum(items))\n";
        let py_tri_b = "def f(items):\n    doc = '''first\n    beta'''\n    return render_doc(doc, len(items), sum(items))\n";
        assert!(!exact_of("tri.py", py_tri_a, py_tri_b), "Python multiline '''...''' diff must not be exact");

        // 6. Go raw backtick string ending with backslash must not poison renamed locals below it.
        let go_a = "func f(items []int) int { sep := `foo\\`; acc := len(items); for _, item := range items { acc += item }; return acc }\n";
        let go_b = "func g(rows []int) int { delim := `foo\\`; tot := len(rows); for _, row := range rows { tot += row }; return tot }\n";
        assert!(exact_of("raw.go", go_a, go_b), "Go raw backtick string ending in backslash must not poison state");

        // 7. JS template literal interpolation: renamed interpolated var is exact; changed literal text is shape-only.
        let js_a = "function f(user, items) { const out = items.map(x => x.trim()).join(','); return `hello ${user}: ${out}`; }\n";
        let js_b = "function g(person, rows) { const res = rows.map(y => y.trim()).join(','); return `hello ${person}: ${res}`; }\n";
        let js_c = "function h(user, items) { const out = items.map(x => x.trim()).join(','); return `goodbye ${user}: ${out}`; }\n";
        assert!(exact_of("tpl.js", js_a, js_b), "JS template with renamed interpolated variable must be exact");
        assert!(!exact_of("tpl.js", js_a, js_c), "JS template with different literal text must not be exact");
    }

    /// danger: false-green: without this guard, `--whole 50` could miss renamed-local copies or spam `build.rs` and tests.
    #[test]
    fn whole_mode_matches_renamed_locals_other_file_only_and_skips_build_rs_and_tests() {
        let existing_fn = r#"pub fn compute_checksum(data: &[u8], seed: u64) -> u64 {
    let mut acc = seed ^ 0x517c_c1b7_2722_0a95;
    let mut idx = 0usize;
    while idx < data.len() {
        let byte = u64::from(data[idx]);
        acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(byte);
        acc ^= acc >> 29;
        if idx % 7 == 0 {
            acc = acc.rotate_left(13).wrapping_add(seed);
        } else {
            acc = acc.rotate_right(7) ^ byte;
        }
        idx += 1;
    }
    acc ^ (data.len() as u64)
}
"#;
        let renamed_fn = r#"pub fn digest_slice(buf: &[u8], salt: u64) -> u64 {
    let mut sum = salt ^ 0x517c_c1b7_2722_0a95;
    let mut pos = 0usize;
    while pos < buf.len() {
        let val = u64::from(buf[pos]);
        sum = sum.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(val);
        sum ^= sum >> 29;
        if pos % 7 == 0 {
            sum = sum.rotate_left(13).wrapping_add(salt);
        } else {
            sum = sum.rotate_right(7) ^ val;
        }
        pos += 1;
    }
    sum ^ (buf.len() as u64)
}
"#;
        let dir = std::env::temp_dir().join(format!("g5-twice-whole-test-{}", std::process::id()));
        git_init_commit(&dir, &[("src/existing.rs", existing_fn)]);

        let fresh = dir.join("src/fresh.rs");
        std::fs::write(&fresh, renamed_fn).unwrap();
        let hits = rust_twins(&fresh, Some(50), None).expect("whole mode runs");
        assert_eq!(hits.len(), 1, "renamed-local copy >= 50 words must match: {hits:?}");
        assert!(
            hits[0].contains(":1: hint: twin: compute_checksum stands already") && hits[0].contains("src/existing.rs:1"),
            "whole hint must carry call + location: {:?}",
            hits[0]
        );

        // build.rs, *_tests.rs, and #[cfg(test)] mod tests must stay silent.
        let build_rs = dir.join("build.rs");
        std::fs::write(&build_rs, renamed_fn).unwrap();
        assert!(rust_twins(&build_rs, Some(50), None).unwrap().is_empty(), "build.rs must be skipped");

        let test_file = dir.join("src/fresh_tests.rs");
        std::fs::write(&test_file, renamed_fn).unwrap();
        assert!(rust_twins(&test_file, Some(50), None).unwrap().is_empty(), "*_tests.rs must be skipped");

        let cfg_test = dir.join("src/in_mod.rs");
        std::fs::write(&cfg_test, format!("#[cfg(test)]\nmod tests {{\n{renamed_fn}}}\n")).unwrap();
        assert!(rust_twins(&cfg_test, Some(50), None).unwrap().is_empty(), "#[cfg(test)] mod tests must be skipped");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: without this guard, key (b) `@ 0.64` could miss near-copies, fire on noise, or break CLI flags.
    #[test]
    fn calls_mode_catches_near_copy_at_0_64_rejects_noise_and_parses_cli() {
        // Seed 24 distinct realistic functions so IDF weights behave like a real multi-module tree.
        let mut noise = String::new();
        for i in 0..24 {
            noise.push_str(&format!(
                "pub fn filler_fn_{i}(input: &str, limit: usize) -> Option<String> {{\n\
                 \x20   let mut out = String::with_capacity(limit);\n\
                 \x20   for part in input.split(',') {{\n\
                 \x20       let clean = part.trim();\n\
                 \x20       if clean.len() > limit {{ out.push_str(\"overflow_{i}\"); return Some(out); }}\n\
                 \x20       out.push_str(clean);\n\
                 \x20       out.push(':');\n\
                 \x20   }}\n\
                 \x20   if out.is_empty() {{ None }} else {{ Some(out) }}\n\
                 }}\n"
            ));
        }
        let existing_tail = r#"pub fn read_tail_sha256(path: &Path, tail_cap: u64) -> Option<String> {
    let mut handle = std::fs::File::open(path).ok()?;
    let meta = handle.metadata().ok()?;
    let total = meta.len();
    let offset = total.saturating_sub(tail_cap);
    handle.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::with_capacity(tail_cap.min(total) as usize);
    handle.read_to_end(&mut bytes).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = hasher.finalize();
    Some(hex_encode_digest(&digest, "tail_sha256_v1"))
}
"#;
        // Near-copy: reordered statements, different locals, extra branch -> whole-body hash differs,
        // but shared rare calls/types/strings score well above 0.64.
        let near_copy = r#"pub fn hash_recent_tail(target: &Path, max_bytes: u64) -> Option<String> {
    let mut hasher = Sha256::new();
    let mut reader = std::fs::File::open(target).ok()?;
    let size = reader.metadata().ok()?.len();
    let start = size.saturating_sub(max_bytes);
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut raw = Vec::with_capacity(max_bytes.min(size) as usize);
    let _read = reader.read_to_end(&mut raw).ok()?;
    if raw.is_empty() {
        return None;
    }
    hasher.update(&raw);
    let out = hasher.finalize();
    Some(hex_encode_digest(&out, "tail_sha256_v1"))
}
"#;
        let unrelated = r#"pub fn render_ascii_table(rows: &[Vec<String>], width: usize) -> String {
    let mut grid = String::new();
    for row in rows {
        let mut line = String::new();
        for cell in row {
            let trimmed = cell.trim();
            if trimmed.len() > width {
                line.push_str(&trimmed[..width]);
            } else {
                line.push_str(trimmed);
            }
            line.push('|');
        }
        grid.push_str(&line);
        grid.push('\n');
    }
    grid
}
"#;
        let dir = std::env::temp_dir().join(format!("g5-twice-calls-test-{}", std::process::id()));
        git_init_commit(&dir, &[("src/noise.rs", &noise), ("src/existing.rs", existing_tail)]);

        let fresh = dir.join("src/fresh.rs");
        std::fs::write(&fresh, near_copy).unwrap();
        assert!(rust_twins(&fresh, Some(50), None).unwrap().is_empty(), "near-copy must differ on exact whole-body hash");
        let hits = rust_twins(&fresh, None, Some(0.64)).expect("calls mode runs");
        assert_eq!(hits.len(), 1, "near-copy must trigger key (b) at 0.64: {hits:?}");
        assert!(
            hits[0].contains(":1: hint: twin: read_tail_sha256") && hits[0].contains("src/existing.rs:1"),
            "calls hint must carry match name and file:line: {:?}",
            hits[0]
        );

        let other = dir.join("src/unrelated.rs");
        std::fs::write(&other, unrelated).unwrap();
        assert!(rust_twins(&other, None, Some(0.64)).unwrap().is_empty(), "unrelated function must stay below 0.64");

        let build_rs = dir.join("build.rs");
        std::fs::write(&build_rs, near_copy).unwrap();
        assert!(rust_twins(&build_rs, None, Some(0.64)).unwrap().is_empty(), "build.rs must be skipped in calls mode");

        // CLI flag parsing contract.
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(parse_cli(&s(&["100", "a.rs"])), Some((CliMode::Window(100), "a.rs".into())));
        assert_eq!(parse_cli(&s(&["--whole", "50", "a.rs"])), Some((CliMode::Rust { whole_min: Some(50), calls_threshold: None }, "a.rs".into())));
        assert_eq!(parse_cli(&s(&["--calls", "0.64", "a.rs"])), Some((CliMode::Rust { whole_min: None, calls_threshold: Some(0.64) }, "a.rs".into())));
        assert_eq!(
            parse_cli(&s(&["--whole", "--calls", "a.rs"])),
            Some((CliMode::Rust { whole_min: Some(50), calls_threshold: Some(0.64) }, "a.rs".into()))
        );
        assert_eq!(parse_cli(&s(&["--bogus", "a.rs"])), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: without this guard, changing `extract_functions`, `lex_rust`, `fn_body_sig_hashes`, or
    /// `fn_call_features` without bumping `EXTRACT_SCHEMA_VERSION` would silently reuse stale cached index records.
    #[test]
    fn extract_schema_version_guards_cached_features() {
        const SAMPLE: &str = r#"pub fn sample_extract(path: &PathBuf, cfg: &SampleConfig) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let limit = cfg.max_bytes;
    let mut raw = Vec::with_capacity(limit);
    file.read_to_end(&mut raw).ok()?;
    Some(format!("prefix_lit:{}", raw.len()))
}
impl std::fmt::Display for SampleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.max_bytes)
    }
}
#[cfg(test)]
mod tests {
    fn ignored_test_helper() { let a = 1 + 2 + 3 + 4 + 5 + 6 + 7 + 8 + 9 + 10; let _ = a; }
}
"#;
        let fns = extract_functions(SAMPLE, 10);
        assert_eq!(fns.len(), 1, "only non-trait, non-test function extracted");
        let mut h = fleetd_infra::crypto::Blake3Running::new();
        h.update(&EXTRACT_SCHEMA_VERSION.to_le_bytes());
        for f in &fns {
            h.update(f.name.as_bytes());
            h.update(&f.line.to_le_bytes());
            h.update(&f.words.to_le_bytes());
            h.update(&f.body_hash.to_le_bytes());
            h.update(&f.sig_hash.to_le_bytes());
            h.update(&(f.feats.len() as u32).to_le_bytes());
            for &feat in &f.feats {
                h.update(&feat.to_le_bytes());
            }
        }
        let fp = h.finalize_u64_le();
        const PINNED_V1_FP: u64 = 0x4165_0c8f_d487_c376;
        assert_eq!(
            (EXTRACT_SCHEMA_VERSION, fp),
            (1, PINNED_V1_FP),
            "extracted function/feature fingerprint changed (got {fp:#018x}); bump EXTRACT_SCHEMA_VERSION and update PINNED_V1_FP"
        );

        // Cache header must reject mismatched schema version or old magic, and accept matching version.
        let dir = std::env::temp_dir().join(format!("g5-twice-schema-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join(INDEX_CACHE_NAME);
        let entry = vec![("src/a.rs".to_string(), CachedFile { mtime_sec: 1, mtime_nsec: 2, file_len: 3, fns })];
        save_index_cache(&cache, 50, &entry);
        assert_eq!(load_index_cache(&cache, 50).len(), 1, "matching schema loads");
        let mut bytes = std::fs::read(&cache).unwrap();
        bytes[8..12].copy_from_slice(&(EXTRACT_SCHEMA_VERSION + 1).to_le_bytes());
        std::fs::write(&cache, &bytes).unwrap();
        assert!(load_index_cache(&cache, 50).is_empty(), "mismatched schema must invalidate cache");
        bytes[..8].copy_from_slice(b"TWICE001");
        std::fs::write(&cache, &bytes).unwrap();
        assert!(load_index_cache(&cache, 50).is_empty(), "old TWICE001 magic must invalidate cache");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
