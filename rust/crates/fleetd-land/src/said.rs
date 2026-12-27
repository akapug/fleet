//! What a compiler or a red test says, held against changes: whose files it speaks of, and who changed a line with a name that it misses.
//! It says whom to look at first and finds nobody guilty.

use crate::kinds::TestId;
use fleetd_infra::text::failed_test;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// `s` without its CSI escape sequences (colours, cursor moves).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
            while chars.next().is_some_and(|c| !('\u{40}'..='\u{7e}').contains(&c)) {}
        } else {
            out.push(c);
        }
    }
    out
}

/// A job's output as it reads on every box: no colours, its checkout one fixed word, and a temp path — a word that begins
/// with `/tmp/`, where a job's own TMPDIR lives — folded the same way, so two runs' temp paths are one. fab checks a job
/// out at `<where the box keeps its jobs>/<attempt>/wt`, and every attempt has a name of its own. What reads so already is
/// not copied: one job of fifteen million signs is asked about each of its hundreds of reds.
pub(crate) fn plain(log: &str) -> Cow<'_, str> {
    let log = if log.contains('\u{1b}') { Cow::Owned(strip_ansi(log)) } else { Cow::Borrowed(log) };
    let mut out = String::with_capacity(log.len());
    let (mut done, mut from) = (0, 0);
    while let Some(at) = log[from..].find("att_").map(|n| from + n) {
        from = at + 4;
        let id = log[from..].bytes().take_while(u8::is_ascii_hexdigit).count();
        if id == 0 {
            continue;
        }
        // The checkout is `/wt`; the job's TMPDIR on the scratch is its sibling `/tmp` (node_runner.rs TMPDIR=).
        let (word, len) = match &log[from + id..] {
            rest if rest.starts_with("/wt") => (JOB_FOLDER, 3),
            rest if rest.starts_with("/tmp") => (TMP_FOLDER, 4),
            _ => continue,
        };
        let start = log[done..at].rfind(|c: char| c.is_whitespace() || "\"'`(),;<>[]{}=:|".contains(c)).map_or(done, |n| done + n + 1);
        out.push_str(&log[done..start]);
        out.push_str(word);
        done = from + id + len;
        from = done;
    }
    let folded = if done == 0 { log } else {
        out.push_str(&log[done..]);
        Cow::Owned(out)
    };
    tmp(folded)
}

/// What a green run printed, line by line, to be held against a red. Made once for a job: it is as long as the job's output.
#[derive(Debug, Default)]
pub struct Green(BTreeSet<String>);

impl Green {
    pub(crate) fn of(printed: &str) -> Self {
        Self(plain(printed).lines().map(|l| alike(l.strip_prefix("| ").unwrap_or(l))).collect())
    }
}

/// It begins like a path, so a word with it is none of a red's words, as the whole path was not.
const JOB_FOLDER: &str = "/JOB";
/// The same for a temp path: the job's TMPDIR and whatever stands under it.
const TMP_FOLDER: &str = "/TMP";

/// A word that is a job's short TMPDIR loses its run's own name to one fixed word, as the checkout's does: fab gives each
/// run `/tmp/fabd-<uid>/t-<10 hex of its scratch>` (node_runner.rs TMPDIR=), a symlink to the job's `att_<hex>/tmp` that
/// the scan above already folds. `/tmp/fabd-1000/t-0123456789ab/1/home` reads `/TMP/1/home`, so two runs' temp paths are
/// one. Only that shape folds: another folder under `/tmp` keeps its name, as two different ones are two causes.
fn tmp(log: Cow<'_, str>) -> Cow<'_, str> {
    if !log.contains("/tmp/") {
        return log;
    }
    let edge = |b: u8| b.is_ascii_whitespace() || b"\"'`(),;<>[]{}=:|".contains(&b);
    let mut out = String::with_capacity(log.len());
    let (mut done, mut from) = (0, 0);
    while let Some(at) = log[from..].find("/tmp/").map(|n| from + n) {
        from = at + 5;
        // Only a word that begins with it: the sign before it ends the word before.
        if at > 0 && !edge(log.as_bytes()[at - 1]) {
            continue;
        }
        let end = log[at..].find(|c: char| c.is_whitespace() || "\"'`(),;<>[]{}=:|".contains(c)).map_or(log.len(), |n| at + n);
        let parts: Vec<&str> = log[at + 5..end].split('/').collect();
        // The short TMPDIR's two names: `fabd-<uid>` then `t-<10 hex>`; what follows them is the job's own content.
        let run = parts.len() >= 2
            && parts[0].strip_prefix("fabd-").is_some_and(|u| !u.is_empty() && u.bytes().all(|b| b.is_ascii_digit()))
            && parts[1].strip_prefix("t-").is_some_and(|h| h.len() == 10 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if !run {
            continue;
        }
        let rest = &log[at + 5 + parts[0].len() + 1 + parts[1].len()..end];
        out.push_str(&log[done..at]);
        out.push_str(TMP_FOLDER);
        out.push_str(rest);
        done = end;
        from = end;
    }
    if done == 0 {
        return log;
    }
    out.push_str(&log[done..]);
    Cow::Owned(out)
}

/// A heading between two rules of one character: it stands over every red of its runner.
fn is_rule(line: &str) -> bool {
    let Some(c) = line.chars().next().filter(|c| !c.is_alphanumeric()) else { return false };
    let three = [c; 3].iter().collect::<String>();
    line.starts_with(&three) && line.ends_with(&three)
}

/// One line as it is held against the lines of a green run.
fn alike(line: &str) -> String {
    truncate_chars(&fold_numbers(line.trim()), MAX_LINE_CHARS)
}

/// Longest failure line kept in a row so one minified line never blows up a message.
pub(crate) const MAX_LINE_CHARS: usize = 240;
/// So many lines of what a test says count, where the first one only announces them.
const MOST_LINES: usize = 8;

/// A compiler warns of many files that are no reason. What stands indented or behind a line number belongs to the line above.
pub(crate) fn without_warnings(said: &str) -> String {
    let mut warns = false;
    let keep = |l: &&str| {
        let goes_on = l.starts_with(|c: char| c.is_whitespace() || c.is_ascii_digit() || c == '|');
        warns = l.to_lowercase().contains("warning") || warns && goes_on;
        !warns
    };
    said.lines().filter(keep).collect::<Vec<_>>().join("\n")
}

/// The lines that say what is wrong, where a compiler marks them; else all. It also says what it built.
pub(crate) fn faults(words: &str) -> String {
    let marked: Vec<&str> = words.lines().filter(|l| l.to_lowercase().contains("error")).collect();
    if marked.is_empty() { words.to_owned() } else { marked.join("\n") }
}

/// Whether one of the words is one of these files. A command may run in a folder of the project, or above it.
pub(crate) fn names_a_file_of(said: &str, paths: &BTreeSet<String>) -> bool {
    paths.iter().any(|p| names_path(said, p))
}

/// Whether `said` names this one file: a word of it that is the path or its end. A command may run in a folder of the
/// project, or above it.
pub(crate) fn names_path(said: &str, path: &str) -> bool {
    let ends = |long: &str, short: &str| long.strip_suffix(short).is_some_and(|before| before.is_empty() || before.ends_with('/'));
    said.split(|c: char| c.is_whitespace() || "\"'`(),;<>[]:".contains(c)).map(|w| w.trim_start_matches("./")).filter(|w| w.contains(['.', '/'])).any(|w| ends(path, w) || ends(w, path))
}

/// Whether a job's words can be read per test: panic blocks, `=== RUN`/`--- FAIL:` blocks. Without one of these every red
/// of a batched job would read the same whole-log reason, so its lines are counted as they are.
pub(crate) fn scoped(log: &str) -> bool {
    log.contains(" panicked at ") || log.contains("=== RUN ") || log.contains("--- FAIL: ")
}

/// The names in a text: words of three letters or more, whatever the language.
pub(crate) fn names(text: &str) -> BTreeSet<String> {
    let word = |w: &&str| w.len() > 2 && !w.starts_with(|c: char| c.is_ascii_digit());
    text.split(|c: char| !c.is_alphanumeric() && c != '_').filter(word).map(String::from).collect()
}

/// The names that a compiler puts in quotes: those of the code, without its own words. A name with a dash is a package.
pub(crate) fn quoted(faults: &str) -> BTreeSet<String> {
    let inside = |l: &str| l.split('`').skip(1).step_by(2).filter(|q| !q.replace("->", "").contains('-')).flat_map(names).collect::<Vec<_>>();
    faults.lines().flat_map(inside).collect()
}

/// The names that changed lines, as a diff prints them, took away and did not write anew.
pub(crate) fn taken_away(lines: &str) -> String {
    let with = |sign: char| lines.lines().filter_map(|l| l.strip_prefix(sign)).flat_map(names).collect::<BTreeSet<String>>();
    with('-').difference(&with('+')).cloned().collect::<Vec<_>>().join(" ")
}

/// Fixed boilerplate words printed by Rust assertion panics: they name no change.
fn assert_fixed(word: &str) -> bool {
    matches!(word, "assertion" | "left" | "right" | "failed")
}

/// Whether `line` announces a Rust `left == right` equality panic (with or without backticks).
fn is_assert_eq(line: &str) -> bool {
    line.contains("assertion `left == right` failed")
        || line.contains("assertion left == right failed")
        || line.contains("assertion failed: `(left == right)`")
}

/// Whether `line` is a Rust assertion panic header whose fixed boilerplate words should not name suspects.
fn is_assert_line(line: &str) -> bool {
    is_assert_eq(line) || line.contains("assertion `") || line.contains("assertion left ") || line.contains("assertion failed")
}

/// The words of a failure line used to name suspects: `faults(line)`'s names without fixed assertion boilerplate.
pub(crate) fn naming_words(line: &str) -> BTreeSet<String> {
    let mut words = names(&faults(line));
    if is_assert_line(line) {
        words.retain(|w| !assert_fixed(w));
    }
    words
}

/// Up to so `few` of these whose changed lines hold the rarest of the names; of equals the last. `all`: also those with none.
pub(crate) fn likeliest(said: &BTreeSet<String>, of: impl Iterator<Item = (usize, Option<String>)>, few: usize, all: bool) -> Vec<usize> {
    likeliest_first(&BTreeSet::new(), said, of, few, all)
}

/// Like [`likeliest`], ranking matches against `first` (e.g. symmetric-difference words between `left` and `right` of a
/// failed equality assert) strictly ahead of matches against `said`, breaking ties by `said` rarity then newest index.
pub(crate) fn likeliest_first(
    first: &BTreeSet<String>,
    said: &BTreeSet<String>,
    of: impl Iterator<Item = (usize, Option<String>)>,
    few: usize,
    all: bool,
) -> Vec<usize> {
    let has: Vec<(usize, BTreeSet<String>, BTreeSet<String>)> = of
        .map(|(n, lines)| {
            lines.map_or_else(
                || (n, BTreeSet::new(), BTreeSet::new()),
                |l| {
                    let own = names(&l);
                    let primary: BTreeSet<String> = own.intersection(first).cloned().collect();
                    let secondary: BTreeSet<String> = own.intersection(said).filter(|w| !first.contains(*w)).cloned().collect();
                    (n, primary, secondary)
                },
            )
        })
        .collect();
    let mut held_first: BTreeMap<&String, usize> = BTreeMap::new();
    let mut held_said: BTreeMap<&String, usize> = BTreeMap::new();
    for (_, p, s) in &has {
        for name in p {
            *held_first.entry(name).or_default() += 1;
        }
        for name in s {
            *held_said.entry(name).or_default() += 1;
        }
    }
    let mut scored: Vec<(f64, f64, usize)> = has
        .iter()
        .map(|(n, p, s)| {
            let sp = p.iter().map(|name| 1.0 / held_first[name] as f64).sum();
            let ss = s.iter().map(|name| 1.0 / held_said[name] as f64).sum();
            (sp, ss, *n)
        })
        .collect();
    scored.retain(|(sp, ss, _)| all || *sp > 0.0 || *ss > 0.0);
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)).then(b.2.cmp(&a.2)));
    scored.into_iter().take(few).map(|(_, _, n)| n).collect()
}

/// So many words in a row are a sentence that somebody wrote; fewer stand everywhere.
const SENTENCE: usize = 4;

/// Every such run of words in these lines. Quotes, the escapes a printed string shows and numbers are no part of them.
fn sentences<'a>(lines: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in lines {
        let line = fold_numbers(&line.replace("\\n", " ").replace("\\t", " ").replace("\\\"", " "));
        let words: Vec<&str> = line.split_whitespace().map(|w| w.trim_matches(['"', '\'', '`', '(', ')', ',', ';'])).collect();
        out.extend(words.windows(SENTENCE).filter(|run| run.iter().all(|w| w.contains(char::is_alphabetic))).map(|run| run.join(" ")));
    }
    out
}

/// The one of these whose new lines hold a sentence that is said and that no other's new lines hold: who wrote what is
/// printed. A line that a change only moved or rewrote is not new. None: no such sentence, or they point at two.
pub(crate) fn wrote(said: &str, of: impl Iterator<Item = (usize, Option<String>)>) -> Option<usize> {
    let said = sentences(said.lines());
    let mut carried: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (n, diff) in of {
        let Some(diff) = diff else { continue };
        let with = |sign: char| sentences(diff.lines().filter_map(move |l| l.strip_prefix(sign)));
        for sentence in with('+').difference(&with('-')).filter(|s| said.contains(*s)) {
            carried.entry(sentence.clone()).or_default().push(n);
        }
    }
    let alone: BTreeSet<usize> = carried.into_values().filter_map(|by| (by.len() == 1).then(|| by[0])).collect();
    alone.first().copied().filter(|_| alone.len() == 1)
}

/// Runner protocol rows, build progress, and test-harness framing that repeat for every failure regardless of cause.
pub(crate) fn is_noise(trimmed: &str) -> bool {
    if trimmed.is_empty() || !trimmed.bytes().any(|b| b.is_ascii_alphanumeric()) {
        return true;
    }
    if ["fabd-node: ", "fab: ", "fab-run: ", "{\"test\":", "crate: ", "Compiling ", "Checking ", "Finished ", "Running ", "Doc-tests ", "Blocking waiting for file lock", "note: run with `RUST_BACKTRACE=", "test result: ", "=== RUN ", "=== PAUSE ", "=== CONT ", "--- FAIL: ", "--- PASS: ", "--- SKIP: "]
        .iter()
        .any(|p| trimmed.starts_with(p))
    {
        return true;
    }
    if matches!(trimmed, "stack backtrace:" | "FAIL" | "PASS") {
        return true;
    }
    if trimmed.starts_with("---- ") && trimmed.ends_with(" ----") {
        return true;
    }
    if trimmed.starts_with("thread '") && trimmed.contains("' panicked at ") && trimmed.ends_with(':') {
        return true;
    }
    if trimmed.starts_with("running ") && (trimmed.ends_with(" test") || trimmed.ends_with(" tests")) {
        return true;
    }
    if is_count_line(trimmed) {
        return true;
    }
    trimmed.starts_with("test ") && (trimmed.ends_with(" ... ok") || trimmed.ends_with(" ... FAILED") || trimmed.ends_with(" ... ignored"))
}

/// What a person needs of the output of a test command that failed, whatever the language.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Red {
    /// The tests it names as failed, each once.
    pub tests: Vec<String>,
    /// Its last lines that say something.
    pub last: Vec<String>,
    /// The job of fab it says it ran in.
    pub job: Option<String>,
}

/// So many last lines: a traceback or a comparison, with what stands around it.
const LAST: usize = 12;

pub(crate) fn red(out: &str) -> Red {
    let plain = |l: &str| l.strip_prefix("| ").unwrap_or(l).chars().filter(|c| !c.is_control() || *c == '\t').collect::<String>().trim_end().to_owned();
    let lines: Vec<String> = out.lines().map(plain).filter(|l| !l.trim().is_empty()).collect();
    let mut tests: Vec<String> = Vec::new();
    for name in lines.iter().filter_map(|l| failed_test(l.trim())) {
        if !tests.iter().any(|had| had.ends_with(name)) {
            tests.push(name.to_owned());
        }
    }
    // Where a test broke is no news to the engine, which folds equal reds, and the first thing its author asks.
    let dots = |l: &str| l.bytes().all(|b| b".FEsSxX".contains(&b)); // a letter a test
    let useful: Vec<&String> = lines.iter().filter(|l| !(is_noise(l.trim()) || tallies(l) || dots(l.trim())) || l.contains("' panicked at ")).collect();
    // Only fab spoke: then the fault is in what it says.
    let useful = if useful.is_empty() { lines.iter().collect() } else { useful };
    let last = useful[useful.len().saturating_sub(LAST)..].iter().map(|l| (*l).clone()).collect();
    let job = lines.iter().rev().find_map(|l| l.strip_prefix("fab: job ")?.split([':', ' ']).next().filter(|j| j.starts_with("job_")));
    Red { tests, last, job: job.map(str::to_owned) }
}

/// What npm says of itself, node's counts, and go's packages that passed or have no tests.
fn tallies(line: &str) -> bool {
    ["npm notice", "npm warn", "\u{2139} ", "ok  \t"].iter().any(|p| line.starts_with(p)) || line.contains("[no test files]")
}

/// A failed command in one line: the tests it names, else its last lines that say something.
pub fn spoken(out: &str) -> String {
    let red = red(out);
    let (few, of) = if red.tests.is_empty() { (&red.last[red.last.len().saturating_sub(3)..], " / ") } else { (&red.tests[..red.tests.len().min(3)], ", ") };
    let said = few.iter().map(|l| truncate_chars(l.trim(), 160)).collect::<Vec<_>>().join(of);
    if red.tests.len() > few.len() { format!("{said} and {} more", red.tests.len() - few.len()) } else { said }
}

/// The runner's own tally of a part it ran: `<prefix>: <n> answers in <n> s`, with the `| ` a tell puts on it (`scripts/land-tests`
/// prints `| kept-client ./cmd/fleet: 50 answers in 62 s`). It counts what ran and how long it took; it says nothing about what is
/// wrong, so it is none of a red's words, whatever the prefix, the part or the program is.
fn is_count_line(trimmed: &str) -> bool {
    let line = trimmed.strip_prefix("| ").unwrap_or(trimmed);
    let Some(at) = line.find("answers in ") else { return false };
    let took = &line[at + "answers in ".len()..];
    let seconds = took.strip_suffix(" s").unwrap_or("");
    let before = line[..at].trim_end();
    !seconds.is_empty()
        && seconds.bytes().all(|b| b.is_ascii_digit())
        && before.contains(": ")
        && before.chars().last().is_some_and(|c| c.is_ascii_digit())
}

/// Collapses standalone numbers (and hex addresses) to `#` while keeping digits inside identifiers and file names (`f17.rs`, `E0432`).
pub(crate) fn fold_numbers(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let prev_alpha = i > 0 && bytes[i - 1].is_ascii_alphabetic();
        if !prev_alpha
            && bytes[i] == b'0'
            && bytes.get(i + 1).is_some_and(|b| matches!(b, b'x' | b'X'))
            && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            i += 2;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            out.push('#');
            continue;
        }
        if !prev_alpha && bytes[i].is_ascii_digit() {
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            out.push('#');
            continue;
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_owned() } else { text.chars().take(max).collect() }
}

fn is_id(word: &str) -> bool {
    let hex = word.strip_prefix("job_").unwrap_or(word);
    hex.len() >= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) && hex.bytes().any(|b| b.is_ascii_digit())
}

/// Normalizes a failure line for cross-run comparison by blanking volatile tokens
/// (temp paths, hex addresses, UUIDs, timestamps, labeled PIDs/ports, host:port, durations,
/// hex SHAs / job & attempt IDs, and Rust panic thread numbers) while preserving bare decimal
/// numbers so distinct values under test stay distinct.
pub fn blank_failure_line(line: &str) -> String {
    let stripped = plain(line);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let no_tmp = blank_tmp_paths(trimmed);
    let no_volatile = blank_volatile(&no_tmp);
    let collapsed = no_volatile.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, MAX_LINE_CHARS)
}

fn blank_tmp_paths(line: &str) -> String {
    let edge = |b: u8| b.is_ascii_whitespace() || b"\"'`(),;<>[]{}=:|".contains(&b);
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        let at_edge = i == 0 || edge(bytes[i - 1]);
        let prefix = if at_edge {
            ["/TMP/", "/private/tmp/", "/var/tmp/", "/dev/shm/", "/tmp/"].into_iter().find(|p| line[i..].starts_with(p))
        } else {
            None
        };
        let Some(prefix) = prefix else {
            let ch = line[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        };
        let mut end = i + prefix.len();
        while end < bytes.len() && !edge(bytes[end]) {
            end += 1;
        }
        out.push_str("/TMP/");
        let rest = &line[i + prefix.len()..end];
        for (idx, seg) in rest.split('/').enumerate() {
            if idx > 0 {
                out.push('/');
            }
            if seg.strip_prefix("tmp.").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')) {
                out.push_str("tmp.#");
            } else if seg.strip_prefix(".tmp").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')) {
                out.push_str(".tmp#");
            } else if !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()) {
                out.push('#');
            } else if idx == 0 && seg.starts_with("Test") {
                let digits = seg.bytes().rev().take_while(u8::is_ascii_digit).count();
                if digits >= 3 && seg.len() > digits + 4 {
                    out.push_str(&seg[..seg.len() - digits]);
                    out.push('#');
                } else {
                    out.push_str(seg);
                }
            } else {
                out.push_str(seg);
            }
        }
        i = end;
    }
    out
}

fn is_blanked_id(word: &str) -> bool {
    if let Some(hex) = word.strip_prefix("job_").or_else(|| word.strip_prefix("att_")) {
        return hex.len() >= 8 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    // Digits alone may be the value under test; require at least one hex letter a-f/A-F.
    if !word.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if word.len() == 7 {
        return word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && word.bytes().any(|b| b.is_ascii_digit());
    }
    (8..=40).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_uuid(rest: &str) -> bool {
    let b = rest.as_bytes();
    if b.len() < 36 || b.get(36).copied().is_some_and(is_word_byte) {
        return false;
    }
    b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && [0..8, 9..13, 14..18, 19..23, 24..36].into_iter().all(|r| b[r].iter().all(u8::is_ascii_hexdigit))
}

fn match_hms(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    if b.len() < 8
        || b[2] != b':'
        || b[5] != b':'
        || !b[0].is_ascii_digit()
        || !b[1].is_ascii_digit()
        || !b[3].is_ascii_digit()
        || !b[4].is_ascii_digit()
        || !b[6].is_ascii_digit()
        || !b[7].is_ascii_digit()
    {
        return None;
    }
    let hh = (b[0] - b'0') * 10 + (b[1] - b'0');
    let mm = (b[3] - b'0') * 10 + (b[4] - b'0');
    let ss = (b[6] - b'0') * 10 + (b[7] - b'0');
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let mut pos = 8;
    if b.get(pos) == Some(&b'.') {
        let frac = rest[pos + 1..].bytes().take_while(u8::is_ascii_digit).count();
        if frac > 0 {
            pos += 1 + frac;
        }
    }
    match b.get(pos).copied() {
        Some(b'Z' | b'z') => pos += 1,
        Some(b'+' | b'-') => {
            let tz = &b[pos + 1..];
            if tz.len() >= 5 && tz[0].is_ascii_digit() && tz[1].is_ascii_digit() && tz[2] == b':' && tz[3].is_ascii_digit() && tz[4].is_ascii_digit() {
                pos += 6;
            } else if tz.len() >= 4 && tz[..4].iter().all(u8::is_ascii_digit) {
                pos += 5;
            }
        }
        _ => {}
    }
    if b.get(pos).copied().is_some_and(|ch| is_word_byte(ch) || ch == b':') {
        return None;
    }
    Some(pos)
}

fn match_timestamp(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    if b.len() >= 19
        && b[4] == b'-'
        && b[7] == b'-'
        && matches!(b[10], b'T' | b't' | b' ')
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
    {
        if let Some(hms) = match_hms(&rest[11..]) {
            return Some(11 + hms);
        }
    }
    match_hms(rest)
}

fn match_labeled_num(rest: &str) -> Option<(usize, usize)> {
    let b = rest.as_bytes();
    let label_len = if b.len() >= 3 && b[..3].eq_ignore_ascii_case(b"pid") {
        3
    } else if b.len() >= 4 && b[..4].eq_ignore_ascii_case(b"port") {
        4
    } else {
        return None;
    };
    let mut pos = label_len;
    if b.get(pos).copied().is_some_and(is_word_byte) {
        return None;
    }
    let mut sep = false;
    while let Some(&ch) = b.get(pos) {
        if matches!(ch, b' ' | b'\t' | b'=' | b':') {
            sep = true;
            pos += 1;
        } else {
            break;
        }
    }
    if !sep {
        return None;
    }
    let digits = rest[pos..].bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || b.get(pos + digits).copied().is_some_and(is_word_byte) {
        return None;
    }
    Some((pos, pos + digits))
}

fn match_host_port(rest: &str) -> Option<(usize, usize)> {
    let host_len = if rest.starts_with("localhost:") {
        "localhost:".len()
    } else if rest.starts_with("[::1]:") {
        "[::1]:".len()
    } else {
        let mut pos = 0;
        let b = rest.as_bytes();
        for oct in 0..4 {
            let d = rest[pos..].bytes().take_while(u8::is_ascii_digit).count();
            if !(1..=3).contains(&d) {
                return None;
            }
            pos += d;
            let want = if oct < 3 { b'.' } else { b':' };
            if b.get(pos) != Some(&want) {
                return None;
            }
            pos += 1;
        }
        pos
    };
    let digits = rest[host_len..].bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || rest.as_bytes().get(host_len + digits).copied().is_some_and(is_word_byte) {
        return None;
    }
    Some((host_len, host_len + digits))
}

fn match_duration(rest: &str) -> Option<usize> {
    let b = rest.as_bytes();
    let int_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if int_len == 0 {
        return None;
    }
    let mut pos = int_len;
    if b.get(pos) == Some(&b'.') {
        let frac = rest[pos + 1..].bytes().take_while(u8::is_ascii_digit).count();
        if frac == 0 {
            return None;
        }
        pos += 1 + frac;
    }
    if b.get(pos) == Some(&b' ') {
        pos += 1;
    }
    let unit = ["ns", "us", "µs", "ms", "s"].into_iter().find(|u| rest[pos..].starts_with(u))?;
    let end = pos + unit.len();
    if b.get(end).copied().is_some_and(is_word_byte) {
        return None;
    }
    Some(end)
}

fn blank_volatile(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &line[i..];
        let prev_word = i > 0 && is_word_byte(bytes[i - 1]);

        // 1. Hex address: 0x[0-9a-fA-F]+
        if !prev_word && (rest.starts_with("0x") || rest.starts_with("0X")) {
            let hex = rest[2..].bytes().take_while(u8::is_ascii_hexdigit).count();
            if hex > 0 && !rest.as_bytes().get(2 + hex).copied().is_some_and(is_word_byte) {
                out.push('#');
                i += 2 + hex;
                continue;
            }
        }
        // 2. UUID: 8-4-4-4-12 hex digits
        if !prev_word && is_uuid(rest) {
            out.push('#');
            i += 36;
            continue;
        }
        // 3. Timestamps (ISO-8601/RFC3339 or HH:MM:SS)
        if !prev_word && (i == 0 || bytes[i - 1] != b':') {
            if let Some(len) = match_timestamp(rest) {
                out.push('#');
                i += len;
                continue;
            }
        }
        // 4. Labeled PID / port: `pid=123`, `pid 123`, `port: 8080`
        if !prev_word {
            if let Some((label_len, total_len)) = match_labeled_num(rest) {
                out.push_str(&rest[..label_len]);
                out.push('#');
                i += total_len;
                continue;
            }
        }
        // 5. Host:port (IPv4:port, localhost:port, [::1]:port)
        if !prev_word {
            if let Some((host_colon_len, total_len)) = match_host_port(rest) {
                out.push_str(&rest[..host_colon_len]);
                out.push('#');
                i += total_len;
                continue;
            }
        }
        // 6. Duration: 12ms, 42 ms, 1.5s, 40us, 40µs, 10ns
        if !prev_word && (i == 0 || bytes[i - 1] != b'.') {
            if let Some(dur_len) = match_duration(rest) {
                out.push('#');
                i += dur_len;
                continue;
            }
        }
        // 7. Rust panic thread number: `thread 'name' (41234) panicked` -> `thread 'name' (#) panicked`.
        // Bare numbers elsewhere are kept intact because they may be the value under test.
        if i > 0 && bytes[i - 1] == b'(' {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && rest[digits..].starts_with(") panicked") {
                out.push('#');
                i += digits;
                continue;
            }
        }
        // 8. Job/attempt IDs (`job_...`, `att_...`) and hex SHAs (requiring at least one a-f/A-F letter).
        if !prev_word && is_word_byte(bytes[i]) {
            let end = i + rest.bytes().take_while(|b| is_word_byte(*b)).count();
            if is_blanked_id(&line[i..end]) {
                out.push('#');
                i = end;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Why a test was red: the line that says it, with numbers folded, and the words of it. Numbers, times and whole paths are none,
/// so two reds that differ in nothing else are one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reason {
    pub line: String,
    /// All the lines it is told by, numbers folded and uncut: where a sentence of them was written is looked up.
    pub text: String,
    pub words: BTreeSet<String>,
    /// For a panicked `left == right`, the words that stand on one side only: they rank first when naming suspects.
    pub diff: BTreeSet<String>,
}

impl Reason {
    /// None: no line is left that the green run does not have too. That is "no words": it equals nothing and proves nothing.
    fn of(lines: &[&str], place: &str, green: &Green) -> Option<Self> {
        let lines: Vec<&str> = lines.iter().copied().filter(|l| !green.0.contains(&alike(l))).collect();
        let first = lines.first()?;
        let plain = |l: &&str| l.split_whitespace().filter(|w| !w.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '/').starts_with('/')).collect::<Vec<_>>().join(" ");
        let mut words = names(&lines.iter().map(plain).chain([place.to_owned()]).collect::<Vec<_>>().join(" "));
        // A job or commit id is another one in every run.
        words.retain(|w| !is_id(w));
        // A line that ends in a colon only announces: its words stand on the line below, and the line a red is told by
        // holds it too, so what it names reaches both the words that are said and the choice of suspects.
        let below = lines.get(1).map(|l| l.trim()).filter(|l| !l.is_empty());
        let said = match (first.trim_end().ends_with(':'), below) {
            (true, Some(next)) => format!("{} {next}", first.trim()),
            _ => first.trim().to_owned(),
        };
        let diff = if is_assert_eq(first) {
            let left = lines[1..].iter().find_map(|l| l.trim_start().strip_prefix("left: "));
            let right = lines[1..].iter().find_map(|l| l.trim_start().strip_prefix("right: "));
            match (left, right) {
                (Some(l), Some(r)) => {
                    let side = |s: &str| {
                        let mut w = names(&plain(&s));
                        w.retain(|w| !is_id(w) && !assert_fixed(w));
                        w
                    };
                    side(l).symmetric_difference(&side(r)).cloned().collect()
                }
                _ => BTreeSet::new(),
            }
        } else {
            BTreeSet::new()
        };
        let text = lines.iter().map(|l| fold_numbers(l.trim())).collect::<Vec<_>>().join("\n");
        (!words.is_empty()).then(|| Self { line: truncate_chars(&fold_numbers(&said), MAX_LINE_CHARS), text, words, diff })
    }
}

/// Extracts the crate name from a workspace panic path like `crates/fleetd-land/src/lib.rs:10:5:` or
/// `rust/crates/fleetd-land/tests/foo.rs:1:1:`. None when the path does not name a crate folder.
fn place_crate(place: &str) -> Option<&str> {
    let path = place.split(':').next().unwrap_or_default().trim_start_matches("./");
    let rest = path.strip_prefix("rust/crates/").or_else(|| path.strip_prefix("crates/"))?;
    rest.split('/').next().filter(|s| !s.is_empty())
}

/// Each time this test says in its job's output why it is red. None: its words are not to be had there. `green` is of a
/// job in which this test passed, empty where there is none: what stands there too is no word of the red.
pub(crate) fn reasons(log: &str, green: &Green, test: &TestId) -> Vec<Reason> {
    let [part, _program, name]: [String; 3] = test.clone().into();
    let log = plain(log);
    let lines: Vec<&str> = log.lines().map(|l| l.strip_prefix("| ").unwrap_or(l)).collect();
    let own = format!("thread '{name}'");
    let mut section_crate: Option<&str> = None;
    let mut panics = Vec::new();
    for (n, &l) in lines.iter().enumerate() {
        if let Some(c) = l.trim().strip_prefix("crate: ").map(str::trim).filter(|c| !c.is_empty()) {
            section_crate = Some(c);
            continue;
        }
        let Some((_, place)) = l.split_once(" panicked at ").filter(|(thread, _)| thread.starts_with(&own)) else {
            continue;
        };
        // Key Rust test words by crate too so two crates with the same test path never share words in a batched job.
        if let Some(c) = section_crate.or_else(|| place_crate(place)) {
            if c != part {
                continue;
            }
        }
        let block: Vec<&str> = lines[n + 1..].iter().copied().take_while(|l| !l.trim().is_empty() && !l.starts_with("note: ") && l.trim() != "stack backtrace:").collect();
        // The rest is mostly times and lists; it counts where the first line only announces it, and what an equality compared.
        let announces = block.first().is_some_and(|l| l.trim_end().ends_with(':'));
        let compared = |l: &str| l.trim_start().starts_with("left: ") || l.trim_start().starts_with("right: ");
        let said: Vec<String> = block.iter().enumerate().filter(|(n, l)| *n == 0 || announces && *n < MOST_LINES || compared(l)).map(|(n, l)| if n == 0 { truncate_chars(l, MAX_LINE_CHARS) } else { (*l).to_owned() }).collect();
        if let Some(reason) = Reason::of(&said.iter().map(String::as_str).collect::<Vec<_>>(), place.split(':').next().unwrap_or_default(), green) {
            panics.push(reason);
        }
    }
    // This test's own "=== RUN" line says the words are Go's, whatever another test of the job printed.
    let began = |l: &&str| l.trim().strip_prefix("=== RUN ").is_some_and(|rest| rest.trim() == name);
    let go = lines.iter().any(began);
    if !panics.is_empty() || (!go && (log.contains("' panicked at ") || log.contains("test result: "))) {
        return panics;
    }
    // `go test` output in a batched job: scope to this test's own `=== RUN <name>` .. `--- FAIL: <name>` block, with its
    // subtests, so another failing test in the same job never bleeds into this test's words.
    if lines.iter().any(|l| l.trim_start().starts_with("=== RUN ") || l.trim_start().starts_with("--- FAIL: ")) {
        let below = format!("{name}/");
        let mut out = Vec::new();
        let mut block: Option<Vec<&str>> = None;
        for (n, &l) in lines.iter().enumerate() {
            let t = l.trim();
            let of = |mark: &str| t.strip_prefix(mark).and_then(|rest| rest.split_whitespace().next());
            if let Some(at) = of("=== RUN ") {
                if at == name {
                    block = Some(Vec::new());
                } else if !at.starts_with(&below) {
                    block = None;
                }
                continue;
            }
            if of("--- FAIL: ") == Some(name.as_str()) {
                if let Some(mut own_lines) = block.take() {
                    // What a test that panics says comes after this line.
                    own_lines.extend(lines.get(n + 1).copied().filter(|next| next.starts_with("panic: ")));
                    out.extend(Reason::of(&own_lines, "", green));
                }
                continue;
            }
            if let Some(at) = of("--- FAIL: ").or_else(|| of("--- PASS: ")).or_else(|| of("--- SKIP: ")) {
                if !at.starts_with(&below) {
                    block = None;
                }
                continue;
            }
            if let Some(own_lines) = block.as_mut() {
                if !is_noise(t) {
                    own_lines.push(l);
                }
            }
        }
        return out;
    }
    // A job of one test in another language prints nothing else of note.
    // A line with no name in it, a test runner's progress marks mostly, says nothing wherever it stands.
    Reason::of(&lines.into_iter().filter(|l| !is_noise(l.trim()) && !is_rule(l.trim()) && !names(l).is_empty()).collect::<Vec<_>>(), "", green).into_iter().collect()
}

/// The words that all of these have, as one reason: what stands in one and not in another is no part of it.
pub(crate) fn common(all: Vec<Reason>) -> Option<Reason> {
    all.into_iter()
        .reduce(|a, b| {
            let diff = match (a.diff.is_empty(), b.diff.is_empty()) {
                (true, _) => b.diff,
                (_, true) => a.diff,
                (false, false) => a.diff.intersection(&b.diff).cloned().collect(),
            };
            Reason { words: a.words.intersection(&b.words).cloned().collect(), diff, ..a }
        })
        .filter(|r| !r.words.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: revert: a test of another language says the same in two runs, and the second red is taken for another one
    #[test]
    fn a_red_of_go_says_the_same_in_two_runs() {
        let test = TestId::try_from(["shop".to_owned(), "./steps/pay".to_owned(), "TestPayRefusesBeforeWriting".to_owned()]).unwrap();
        // What `go test -v` prints, between the lines of the runner.
        let run = |box_: &str, dir: &str, took: &str, said: &str| {
            format!("fabd-node: warm target slot {took} leased on {box_}\n=== RUN   TestPayRefusesBeforeWriting\n    pay_test.go:88: {dir}/disk.img after {took}ms: {said}\n--- FAIL: TestPayRefusesBeforeWriting (0.{took}s)\nFAIL\nFAIL\tshop/steps/pay\t0.{took}s\nFAIL\nfab: exit=1\n")
        };
        let one = reasons(&run("one", "/tmp/TestPay123/001", "53", "wrote 3 blocks, want none"), &Green::default(), &test);
        let two = reasons(&run("two", "/var/tmp/TestPay9/002", "871", "wrote 17 blocks, want none"), &Green::default(), &test);
        assert!(one.len() == 1 && two.len() == 1 && one[0].words == two[0].words, "{one:?}\n{two:?}");
        let other = reasons(&run("two", "/tmp/TestPay9/002", "871", "no such image"), &Green::default(), &test);
        assert!(!one[0].words.is_subset(&other[0].words), "{other:?}");
    }

    /// danger: revert: a sentence that two changes wrote, or that was only rewritten, sends the search after an innocent one
    #[test]
    fn a_printed_sentence_leads_to_the_one_change_that_wrote_it() {
        // As a red of two equal outputs printed it, and the line of code that wrote it.
        let red = "assertion `left == right` failed\n  left: \"task/# add [open]\\n  it does not say what done is; to make it whole: fab task update task/# --criterion TEXT --ref PATH\\n\"";
        let wrote_it = "+                say.out(&format!(\"  {why}; to make it whole: fab task update {id} --criterion TEXT --ref PATH\"));";
        let rewrote = "-usage: fab task update ID --criterion TEXT --ref PATH\n+usage: comment [--stdin] | fab task update ID --criterion TEXT --ref PATH";
        let of = |diffs: &[&str]| wrote(red, diffs.iter().enumerate().map(|(n, d)| (n, Some(d.to_string()))));
        assert_eq!(of(&[rewrote, wrote_it, "+let whole = make(task);"]), Some(1));
        assert_eq!(of(&[wrote_it, wrote_it]), None, "two carry it");
        assert_eq!(of(&[rewrote, "+nothing of it"]), None, "nobody carries it");

        // Left == right panic diff words: symmetric difference ranks first, fixed assert words name nobody, human line stays unchanged.
        let notary_test = TestId::try_from(["fleetd-front", "suite", "notary::status_and_digest_answer"].map(String::from)).unwrap();
        let left_val = r#"["{\"seat\": \"seat-a\", \"witness_checked\": null, \"standing_gap\": null, \"cold_checks\": 0}"]"#;
        let right_val = r#"["{\"seat\": \"seat-a\", \"witness_checked\": null, \"cold_checks\": 0}"]"#;
        let cases: &[(&str, &str, &[&str], &[usize])] = &[
            (
                "assertion `left == right` failed: status_clean_json",
                "backticked notary 2f380f608e81: standing_gap names notary alone; left/right/failed name nobody",
                &[
                    "+// right failed stop-by-hand",
                    "+// owed-ask-closes unrelated",
                    "+    pub standing_gap: Option<u64>,",
                    "+// assertion left failed devin",
                ],
                &[2],
            ),
            (
                "assertion left == right failed: status_clean_json",
                "unbackticked format: standing_gap names notary alone",
                &[
                    "+// assertion left right failed",
                    "+    standing_gap: None,",
                ],
                &[1],
            ),
            (
                "assertion `left == right` failed: status_clean_json",
                "diff words rank strictly ahead of header words",
                &[
                    "+fn status_clean_json() {}",
                    "+let standing_gap = None;",
                ],
                &[1, 0],
            ),
        ];
        for &(head, label, diffs, want) in cases {
            let log = format!(
                "thread 'notary::status_and_digest_answer' (281821) panicked at crates/fleetd-front/tests/notary.rs:657:9:\n{head}\n  left: {left_val}\n right: {right_val}\nnote: run with `RUST_BACKTRACE=1`\n"
            );
            let reason = common(reasons(&log, &Green::default(), &notary_test)).expect(label);
            assert_eq!(reason.line, head, "human line must stay unchanged: {label}");
            assert_eq!(reason.diff, BTreeSet::from(["standing_gap".to_owned()]), "{label}");
            let got = likeliest_first(
                &reason.diff,
                &naming_words(&reason.line),
                diffs.iter().enumerate().map(|(n, d)| (n, Some((*d).to_owned()))),
                6,
                false,
            );
            assert_eq!(got, want, "{label}");
        }
        // Interleaved stderr panic missing `right:` followed by clean failures block recovers diff via common().
        let split_log = format!(
            "thread 'notary::status_and_digest_answer' (1) panicked at crates/fleetd-front/tests/notary.rs:657:9:\nassertion `left == right` failed: status_clean_json\n  left: {left_val}\n\n---- notary::status_and_digest_answer stdout ----\nthread 'notary::status_and_digest_answer' (1) panicked at crates/fleetd-front/tests/notary.rs:657:9:\nassertion `left == right` failed: status_clean_json\n  left: {left_val}\n right: {right_val}\nnote: run with `RUST_BACKTRACE=1`\n"
        );
        let recovered = common(reasons(&split_log, &Green::default(), &notary_test)).expect("recovered diff");
        assert_eq!(recovered.diff, BTreeSet::from(["standing_gap".to_owned()]));
        // Two runs sharing one real diff word and differing in run noise keep only the common diff word.
        let run1 = "thread 'notary::status_and_digest_answer' (1) panicked at crates/fleetd-front/tests/notary.rs:657:9:\nassertion `left == right` failed: status_clean_json\n  left: \"standing_gap run_alpha_noise\"\n right: \"\"\n";
        let run2 = "thread 'notary::status_and_digest_answer' (2) panicked at crates/fleetd-front/tests/notary.rs:657:9:\nassertion `left == right` failed: status_clean_json\n  left: \"standing_gap run_beta_noise\"\n right: \"\"\n";
        let both: Vec<Reason> = reasons(run1, &Green::default(), &notary_test).into_iter().chain(reasons(run2, &Green::default(), &notary_test)).collect();
        assert_eq!(common(both).unwrap().diff, BTreeSet::from(["standing_gap".to_owned()]));
    }

    #[test]
    fn two_failing_go_tests_in_one_batched_job_keep_their_own_words() {
        let a = TestId::try_from(["shop", "./steps/pay", "TestAlpha"].map(String::from)).unwrap();
        let b = TestId::try_from(["shop", "./steps/pay", "TestBeta"].map(String::from)).unwrap();
        let c = TestId::try_from(["shop", "./steps/pay", "TestPassed"].map(String::from)).unwrap();
        let log = "=== RUN   TestAlpha\n    pay_test.go:11: alpha_only_token failed\n--- FAIL: TestAlpha (0.01s)\n=== RUN   TestBeta\n    pay_test.go:22: beta_only_token exploded\n--- FAIL: TestBeta (0.02s)\n=== RUN   TestPassed\n--- PASS: TestPassed (0.00s)\nFAIL\n";
        let ra = reasons(log, &Green::default(), &a);
        let rb = reasons(log, &Green::default(), &b);
        let rc = reasons(log, &Green::default(), &c);
        assert_eq!(ra.len(), 1, "{ra:?}");
        assert_eq!(rb.len(), 1, "{rb:?}");
        assert!(rc.is_empty(), "{rc:?}");
        assert!(ra[0].words.contains("alpha_only_token") && !ra[0].words.contains("beta_only_token"));
        assert!(rb[0].words.contains("beta_only_token") && !rb[0].words.contains("alpha_only_token"));
    }
    /// danger: revert: a red that loses its words counts as the hunted one, whatever it was red for
    #[test]
    fn a_go_red_keeps_its_words_in_a_batched_job_as_the_runner_prints_it() {
        let test = TestId::try_from(["go", "./pay", "TestAlpha"].map(String::from)).unwrap();
        let said = |log: &str| reasons(log, &Green::default(), &test).into_iter().flat_map(|r| r.words).collect::<Vec<_>>().join(" ");
        // scripts/land-tests: a header of its own for every red test, then what "go test -json" gave for it.
        let subtest = "| go ./pay TestAlpha\n| === RUN   TestAlpha\n| === RUN   TestAlpha/card\n|     pay_test.go:11: alpha_only_token failed\n| --- FAIL: TestAlpha (0.01s)\n|     --- FAIL: TestAlpha/card (0.00s)\n";
        assert!(said(subtest).contains("alpha_only_token"), "{:?}", said(subtest));
        let with_rust = "| go ./pay TestAlpha\n| === RUN   TestAlpha\n|     pay_test.go:11: alpha_only_token failed\n| --- FAIL: TestAlpha (0.01s)\nthread 'other::test' panicked at src/lib.rs:1:1:\nrust_only_token\n\ntest result: FAILED. 0 passed; 1 failed\n";
        assert!(said(with_rust).contains("alpha_only_token") && !said(with_rust).contains("rust_only_token"), "{:?}", said(with_rust));
        let panic = "| go ./pay TestAlpha\n| === RUN   TestAlpha\n| --- FAIL: TestAlpha (0.01s)\n| panic: alpha_only_token [recovered]\n| go ./pay TestBeta\n| === RUN   TestBeta\n|     pay_test.go:22: beta_only_token exploded\n| --- FAIL: TestBeta (0.02s)\n";
        assert!(said(panic).contains("alpha_only_token") && !said(panic).contains("beta_only_token"), "{:?}", said(panic));
    }

    /// danger: revert: two Rust tests with the same path in different crates must never share words in a batched job
    #[test]
    fn rust_tests_with_same_path_in_different_crates_keep_their_own_words() {
        let a = TestId::try_from(["crate-a", "crate-a", "parse::works"].map(String::from)).unwrap();
        let b = TestId::try_from(["crate-b", "crate-b", "parse::works"].map(String::from)).unwrap();
        let said = |log: &str, t: &TestId| reasons(log, &Green::default(), t).into_iter().flat_map(|r| r.words).collect::<Vec<_>>().join(" ");

        // Case 1: runner `| crate: <name>` headers (as emitted by `scripts/land-tests-cargo`).
        let by_header = "| crate: crate-a\n---- parse::works stdout ----\nthread 'parse::works' panicked at src/lib.rs:10:5:\nalpha_only_fault\n\n| crate: crate-b\n---- parse::works stdout ----\nthread 'parse::works' panicked at src/lib.rs:20:5:\nbeta_only_fault\n\ntest result: FAILED.\n";
        assert!(said(by_header, &a).contains("alpha_only_fault") && !said(by_header, &a).contains("beta_only_fault"), "{:?}", said(by_header, &a));
        assert!(said(by_header, &b).contains("beta_only_fault") && !said(by_header, &b).contains("alpha_only_fault"), "{:?}", said(by_header, &b));

        // Case 2: workspace paths `crates/<crate>/...` without headers.
        let by_path = "thread 'parse::works' (11) panicked at crates/crate-a/src/parse.rs:10:5:\nalpha_path_fault\n\nthread 'parse::works' (12) panicked at crates/crate-b/src/parse.rs:20:5:\nbeta_path_fault\n\ntest result: FAILED.\n";
        assert!(said(by_path, &a).contains("alpha_path_fault") && !said(by_path, &a).contains("beta_path_fault"), "{:?}", said(by_path, &a));
        assert!(said(by_path, &b).contains("beta_path_fault") && !said(by_path, &b).contains("alpha_path_fault"), "{:?}", said(by_path, &b));
    }

    /// danger: revert: a tool's banner and the job's own folder are taken for what a red says, so the guilty change stays
    #[test]
    fn a_banner_and_the_jobs_folder_are_no_words_of_a_red() {
        let test = TestId::try_from(["shared", "shared", "tests/sets.test.ts"].map(String::from)).unwrap();
        // What vitest prints, with its colours, in the checkout of one attempt on one box.
        let run = |home: &str, att: &str, took: u64, said: &str| {
            let banner = format!("\u{1b}[1m\u{1b}[46m RUN \u{1b}[49m\u{1b}[22m \u{1b}[36mv4.1.0 \u{1b}[39m\u{1b}[90m{home}/hot/jobs/att_{att}/wt/packages/shared\u{1b}[39m\n");
            let marks = if said.is_empty() { "\u{1b}[32m·\u{1b}[39m" } else { "\u{1b}[33m··\u{1b}[39mx··" };
            format!("{banner}{marks}\n⎯⎯⎯ Failed Tests 1 ⎯⎯⎯\n{said}    at {}/hot/jobs/att_{att}/wt/packages/shared/x.ts\n Duration  {took}ms\n", &home[1..])
        };
        let said = |log: &str, green: &str| common(reasons(log, &Green::of(green), &test));
        let green = run("/srv/green/fabd", "0123456789ab", 41, "");
        let wrong = "AssertionError: expected '25-21,19-25' to be '25-21, 19-25'\n";
        let one = said(&run("/srv/one/fabd", "b6d6cd1fb7e8", 53, wrong), "").unwrap();
        let two = said(&run("/srv/two/fabd", "f0f5a3ec2e37", 871, wrong), "").unwrap();
        assert_eq!(one, two, "one red on two boxes");
        assert!(one.line.contains("/JOB/packages/shared") && !one.line.contains("att_"), "{one:?}");
        let one = said(&run("/srv/one/fabd", "b6d6cd1fb7e8", 53, wrong), &green).unwrap();
        let other = said(&run("/srv/two/fabd", "f0f5a3ec2e37", 871, "TypeError: cannot read the size of nothing\n"), &green).unwrap();
        assert!(one.line.starts_with("AssertionError"), "{one:?}");
        assert!(!one.words.is_subset(&other.words) && !other.words.is_subset(&one.words), "two reds with one banner are two: {one:?} {other:?}");
        assert_eq!(said(&run("/srv/one/fabd", "b6d6cd1fb7e8", 53, ""), &green), None, "nothing but what green says too is no words");
    }

    /// danger: false-green: blanking must collapse run-specific volatile tokens (temp paths, hex addresses, UUIDs, hex SHAs, pid/port/host:port, durations, timestamps, panic thread IDs) while keeping bare numbers and distinct failure words apart
    #[test]
    fn blank_failure_line_collapses_numbers_shas_and_temp_paths_without_blurring_distinct_causes() {
        let a = blank_failure_line("sh: 0: cannot open /tmp/fabd-1000/t-0550fc7868/tmp.hYBZ9RKWnv/t/scripts/build-fleetc.sh at 30c1e797c3 (job_e4311ddc3f8a8cb28c01b5cc)");
        let b = blank_failure_line("sh: 0: cannot open /var/tmp/tmp.ZZZZZZZZZZ/t/scripts/build-fleetc.sh at a4aa1c89ef (job_0123456789abcdef01234567)");
        assert_eq!(a, b);
        assert_eq!(a, "sh: 0: cannot open /TMP/tmp.#/t/scripts/build-fleetc.sh at # (#)");
        let other = blank_failure_line("sh: 0: cannot open /var/tmp/tmp.ZZZZZZZZZZ/t/scripts/other.sh at a4aa1c89ef (job_0123456789abcdef01234567)");
        assert_ne!(a, other);
        let go_a = blank_failure_line("open /tmp/TestPay123456/001/.tmpAbC123/disk.img failed at 6be4f70add06b98b615c6b0be9972b341ddd3c0e");
        let go_b = blank_failure_line("open /var/tmp/TestPay987654/002/.tmpXyZ999/disk.img failed at a4aa1c8");
        assert_eq!(go_a, go_b);
        assert_eq!(blank_failure_line("   "), "");

        // Bare decimal numbers (including 4+ and 8+ digit values under test) must stay distinct.
        assert_ne!(blank_failure_line("expected 1000, got 1234"), blank_failure_line("expected 1000, got 98765432"));
        assert_eq!(blank_failure_line("expected 1000, got 98765432"), "expected 1000, got 98765432");

        // Rust panic thread numbers are blanked while file:line and values stay intact.
        assert_eq!(blank_failure_line("thread 'foo' (41234) panicked at x.rs:1"), blank_failure_line("thread 'foo' (99887) panicked at x.rs:1"));
        assert_eq!(blank_failure_line("thread 'foo' (41234) panicked at x.rs:1"), "thread 'foo' (#) panicked at x.rs:1");

        // Truly volatile tokens still collapse across runs.
        let vol_a = blank_failure_line("2026-12-25T16:58:55.123Z pid=1234 port: 8080 127.0.0.1:41234 localhost:9001 [::1]:5555 addr 0xdeadbeef id 550e8400-e29b-41d4-a716-446655440000 took 12ms (42 ms)");
        let vol_b = blank_failure_line("2026-12-26T01:02:03Z pid=99887 port: 9090 127.0.0.1:59999 localhost:7777 [::1]:6666 addr 0x1234 id 11111111-2222-3333-4444-555555555555 took 1.5s (917 ms)");
        assert_eq!(vol_a, vol_b);
    }
}
