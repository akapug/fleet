//! What a compiler or a red test says, held against changes: whose files it speaks of, and who changed a line with a name that it misses.
//! It says whom to look at first and finds nobody guilty.

use crate::kinds::TestId;
use std::collections::{BTreeMap, BTreeSet};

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

/// Up to so `few` of these whose changed lines hold the rarest of the names; of equals the last. `all`: also those with none.
pub(crate) fn likeliest(said: &BTreeSet<String>, of: impl Iterator<Item = (usize, Option<String>)>, few: usize, all: bool) -> Vec<usize> {
    let has: Vec<(usize, BTreeSet<String>)> = of.map(|(n, lines)| (n, lines.map_or_else(BTreeSet::new, |l| names(&l).intersection(said).cloned().collect()))).collect();
    let mut held_by: BTreeMap<&String, usize> = BTreeMap::new();
    has.iter().flat_map(|(_, names)| names).for_each(|name| *held_by.entry(name).or_default() += 1);
    let mut scored: Vec<(f64, usize)> = has.iter().map(|(n, names)| (names.iter().map(|name| 1.0 / held_by[name] as f64).sum(), *n)).collect();
    scored.retain(|(score, _)| all || *score > 0.0);
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    scored.into_iter().take(few).map(|(_, n)| n).collect()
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
    for name in lines.iter().filter_map(|l| failed(l.trim())) {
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

/// The test that a runner's line names as failed: cargo, go, unittest, pytest, TAP, node, jest and vitest.
fn failed(line: &str) -> Option<&str> {
    if let Some(name) = line.strip_prefix("test ").and_then(|l| l.strip_suffix(" ... FAILED")) {
        return Some(name);
    }
    if let Some(rest) = line.strip_prefix("--- FAIL: ") {
        return rest.split_whitespace().next();
    }
    if let Some(rest) = line.strip_prefix("not ok ") {
        return rest.split_once(" - ").map(|(_, name)| name);
    }
    let by_mark = |mark: &str| line.strip_prefix(mark).map(str::trim).filter(|name| !name.is_empty() && !name.ends_with(':'));
    if let Some(name) = ["\u{2715} ", "\u{2716} ", "\u{d7} "].into_iter().find_map(by_mark) {
        return Some(name);
    }
    let rest = ["FAIL: ", "ERROR: ", "FAILED ", "ERROR "].into_iter().find_map(|mark| line.strip_prefix(mark))?;
    let pytest = || rest.split(" - ").next().filter(|name| name.contains("::"));
    let unittest = || (line.contains(": ") && rest.contains(" (") && rest.ends_with(')')).then_some(rest);
    unittest().or_else(pytest)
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

/// Why a test was red: the line that says it, with numbers folded, and the words of it. Numbers, times and whole paths are none,
/// so two reds that differ in nothing else are one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reason {
    pub line: String,
    pub words: BTreeSet<String>,
}

impl Reason {
    fn of(lines: &[&str], place: &str) -> Option<Self> {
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
        (!words.is_empty()).then(|| Self { line: truncate_chars(&fold_numbers(&said), MAX_LINE_CHARS), words })
    }
}

/// Extracts the crate name from a workspace panic path like `crates/fleetd-land/src/lib.rs:10:5:` or
/// `rust/crates/fleetd-land/tests/foo.rs:1:1:`. None when the path does not name a crate folder.
fn place_crate(place: &str) -> Option<&str> {
    let path = place.split(':').next().unwrap_or_default().trim_start_matches("./");
    let rest = path.strip_prefix("rust/crates/").or_else(|| path.strip_prefix("crates/"))?;
    rest.split('/').next().filter(|s| !s.is_empty())
}

/// Each time this test says in its job's output why it is red. None: its words are not to be had there.
pub(crate) fn reasons(log: &str, test: &TestId) -> Vec<Reason> {
    let [part, _program, name]: [String; 3] = test.clone().into();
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
        if let Some(reason) = Reason::of(&said.iter().map(String::as_str).collect::<Vec<_>>(), place.split(':').next().unwrap_or_default()) {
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
                    out.extend(Reason::of(&own_lines, ""));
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
    Reason::of(&lines.into_iter().filter(|l| !is_noise(l.trim())).collect::<Vec<_>>(), "").into_iter().collect()
}

/// The words that all of these have, as one reason: what stands in one and not in another is no part of it.
pub(crate) fn common(all: Vec<Reason>) -> Option<Reason> {
    all.into_iter().reduce(|a, b| Reason { words: a.words.intersection(&b.words).cloned().collect(), ..a }).filter(|r| !r.words.is_empty())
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
        let one = reasons(&run("one", "/tmp/TestPay123/001", "53", "wrote 3 blocks, want none"), &test);
        let two = reasons(&run("two", "/var/tmp/TestPay9/002", "871", "wrote 17 blocks, want none"), &test);
        assert!(one.len() == 1 && two.len() == 1 && one[0].words == two[0].words, "{one:?}\n{two:?}");
        let other = reasons(&run("two", "/tmp/TestPay9/002", "871", "no such image"), &test);
        assert!(!one[0].words.is_subset(&other[0].words), "{other:?}");
    }

    #[test]
    fn two_failing_go_tests_in_one_batched_job_keep_their_own_words() {
        let a = TestId::try_from(["shop", "./steps/pay", "TestAlpha"].map(String::from)).unwrap();
        let b = TestId::try_from(["shop", "./steps/pay", "TestBeta"].map(String::from)).unwrap();
        let c = TestId::try_from(["shop", "./steps/pay", "TestPassed"].map(String::from)).unwrap();
        let log = "=== RUN   TestAlpha\n    pay_test.go:11: alpha_only_token failed\n--- FAIL: TestAlpha (0.01s)\n=== RUN   TestBeta\n    pay_test.go:22: beta_only_token exploded\n--- FAIL: TestBeta (0.02s)\n=== RUN   TestPassed\n--- PASS: TestPassed (0.00s)\nFAIL\n";
        let ra = reasons(log, &a);
        let rb = reasons(log, &b);
        let rc = reasons(log, &c);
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
        let said = |log: &str| reasons(log, &test).into_iter().flat_map(|r| r.words).collect::<Vec<_>>().join(" ");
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
        let said = |log: &str, t: &TestId| reasons(log, t).into_iter().flat_map(|r| r.words).collect::<Vec<_>>().join(" ");

        // Case 1: runner `| crate: <name>` headers (as emitted by `scripts/land-tests-cargo`).
        let by_header = "| crate: crate-a\n---- parse::works stdout ----\nthread 'parse::works' panicked at src/lib.rs:10:5:\nalpha_only_fault\n\n| crate: crate-b\n---- parse::works stdout ----\nthread 'parse::works' panicked at src/lib.rs:20:5:\nbeta_only_fault\n\ntest result: FAILED.\n";
        assert!(said(by_header, &a).contains("alpha_only_fault") && !said(by_header, &a).contains("beta_only_fault"), "{:?}", said(by_header, &a));
        assert!(said(by_header, &b).contains("beta_only_fault") && !said(by_header, &b).contains("alpha_only_fault"), "{:?}", said(by_header, &b));

        // Case 2: workspace paths `crates/<crate>/...` without headers.
        let by_path = "thread 'parse::works' (11) panicked at crates/crate-a/src/parse.rs:10:5:\nalpha_path_fault\n\nthread 'parse::works' (12) panicked at crates/crate-b/src/parse.rs:20:5:\nbeta_path_fault\n\ntest result: FAILED.\n";
        assert!(said(by_path, &a).contains("alpha_path_fault") && !said(by_path, &a).contains("beta_path_fault"), "{:?}", said(by_path, &a));
        assert!(said(by_path, &b).contains("beta_path_fault") && !said(by_path, &b).contains("alpha_path_fault"), "{:?}", said(by_path, &b));
    }
}
