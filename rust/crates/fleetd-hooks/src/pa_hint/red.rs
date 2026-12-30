//! What a failed test run says about its first failure: the test, the line, the message and both values, read from the
//! runner's own text (cargo, go, pytest, unittest, vitest) or from the block fab's failure_debug.sh prints after it.
use fleetd_infra::programtext::{MACHINE_OPENERS, UPKEEP_WIRES};
use fleetd_infra::transcript::REPL_TOOLS;

use crate::settle::GUARDED;

// A message is quoted, never the whole diff: the note must stay shorter than reading the log again.
const MAX_LINE_BYTES: usize = 220;
// How far above a vitest FAIL line its own message may stand (the `Failed Tests` banner prints it two lines above).
const VITEST_ABOVE_LINES: usize = 5;
// How far below its header a failure's own lines may start (a long custom message before left/right, a vitest diff).
const MAX_BODY_LINES: usize = 60;
const FAB_BLOCK: &str = "[fab.test.failure_debug] ";

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Red {
    pub(crate) test: String,
    pub(crate) place: Option<String>,
    pub(crate) message: Printed,
}

/// What a failed test printed, as far as a note may show it: the assertion's own line and its two values.
#[derive(Clone, Debug, Default)]
pub(crate) struct Printed {
    pub(crate) lines: Vec<String>,
    /// The lines of a text with an order in it that are not shown.
    pub(crate) left_out: usize,
    /// First continuation line when no comparison sides exist (e.g. stderr under `directory build: exit status 2`), used only for failure-line comparison.
    pub(crate) detail: Option<String>,
}

impl PartialEq for Printed {
    fn eq(&self, other: &Self) -> bool {
        self.lines == other.lines && self.left_out == other.left_out
    }
}

impl Printed {
    /// `body` is the whole message, so that an order below the lines shown is seen too; `value` tells its lines with a value.
    fn of<'a>(body: impl IntoIterator<Item = &'a str>, value: fn(&str) -> bool) -> Self {
        let body: Vec<&str> = body.into_iter().map(str::trim).filter(|l| !l.is_empty()).collect();
        let Some((&head, rest)) = body.split_first() else { return Self::default() };
        // What a debugger cut out of a text can be an order.
        if !body.iter().any(|l| orders(l) || l.contains(" characters more)")) {
            let side_lines = sides(rest, value);
            let detail = side_lines.is_empty().then(|| rest.first().copied()).flatten().map(str::to_owned);
            return Self { lines: std::iter::once(head).chain(side_lines).map(short).collect(), left_out: 0, detail };
        }
        // Its other lines belong to the order. What the runner wrote does not, nor a value without one.
        let runners = ["assertion `left == right` failed", "assertion `left != right` failed", "assertion `left matches right` failed"];
        let Some(asserted) = runners.into_iter().find(|r| head.starts_with(r)) else {
            return Self { lines: Vec::new(), left_out: body.len(), detail: None };
        };
        let values = sides(rest, side).into_iter().filter(|l| !orders(l));
        let lines: Vec<String> = std::iter::once(asserted).chain(values).map(short).collect();
        let left_out = body.len() - lines.len() + usize::from(asserted != head);
        Self { lines, left_out, detail: None }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.left_out == 0
    }
}

/// Whether a printed line holds what an agent could take for its own work: a call of a tool, or the words a program opens a
/// message to an agent with.
pub(crate) fn orders(line: &str) -> bool {
    // A value is printed with its line breaks escaped: the `n` of `\n` is no letter of the word after it.
    let starts = |before: &str| {
        !before.ends_with(|c: char| c.is_alphanumeric() || c == '_') || before.strip_suffix(['n', 'r', 't']).is_some_and(|b| b.ends_with('\\'))
    };
    let called = |tool: &&str| line.match_indices(*tool).any(|(at, _)| line[at + tool.len()..].starts_with('(') && starts(&line[..at]));
    GUARDED.iter().chain(&REPL_TOOLS).any(called)
        || MACHINE_OPENERS.iter().chain(UPKEEP_WIRES).chain(&["mcp__", "[ACT]", "[fleet"]).any(|m| line.contains(m))
}

// The first line with a value, and the first of the other side.
fn sides<'a>(rest: &[&'a str], value: fn(&str) -> bool) -> Vec<&'a str> {
    let word = |l: &str| l.split([' ', ':', '\t']).next().map(str::to_owned);
    let mut values = rest.iter().copied().filter(|l| value(l));
    let first = values.next();
    let other = first.and_then(|f| values.find(|l| word(l) != word(f)));
    first.into_iter().chain(other).collect()
}

// `left: 1`, `expected: 1`, `actual  : 2`.
fn side(line: &str) -> bool {
    ["left", "right", "expected", "actual", "got", "want"].iter().any(|s| line.strip_prefix(s).is_some_and(|l| l.trim_start().starts_with(':')))
}

// A side, or a changed line of a diff.
fn changed(line: &str) -> bool {
    side(line) || (line.starts_with("- ") || line.starts_with("+ ")) && line.len() > 4 && !matches!(line, "- Expected" | "+ Received")
}

impl Red {
    /// Test, place and message, with both sides where the message compares two.
    pub(crate) fn told(&self) -> bool {
        !self.test.is_empty() && self.place.is_some() && self.has_message()
    }

    /// A message that names a comparison without its two values.
    fn lacks_sides(&self) -> bool {
        let has = |side: &str| self.message.lines.iter().any(|l| l.contains(side));
        self.message.left_out == 0 && self.message.lines.first().is_some_and(|l| l.starts_with("assertion `left ") || l.starts_with("assertion failed: `(left "))
            && !(has("left:") && has("right:"))
    }

    /// Whether the runner's words are here, not only a name or a header.
    pub(crate) fn has_message(&self) -> bool {
        !self.message.is_empty() && !self.lacks_sides()
    }

    /// Whether the message holds what the run saw, not only the asserted source text.
    pub(crate) fn valued(&self) -> bool {
        let bare = |l: &String| ["assertion failed: ", "assert "].iter().any(|p| l.starts_with(p)) && !l.contains("==");
        self.has_message() && !(self.message.left_out == 0 && self.message.lines.len() == 1 && self.message.lines.iter().all(bare))
    }
}

/// Every failure a text shows, in its order. `names` holds each failed test once; a failure's own lines may be missing.
#[derive(Debug, Default)]
pub(crate) struct Reds {
    pub(crate) names: Vec<String>,
    /// The first failure as fab's selector line names it.
    pub(crate) id: Option<String>,
    shown: Vec<Red>,
    /// The debugger's answer for the first failure: its place and values survive a filter inside the job.
    block: Option<Red>,
    /// A vitest message the text holds but this reader did not read as one test's: several failing tests stand above one
    /// message, or the message stands too far above the FAIL line to be sure whose it is. The note then says where it is.
    holds_message: bool,
}

impl Reds {
    /// Whether the text holds a vitest message the reader did not read as one test's own (see [`Reds::holds_message`]).
    pub(crate) fn holds_message(&self) -> bool {
        self.holds_message
    }

    pub(crate) fn told(&self) -> Option<&Red> {
        self.shown.iter().chain(&self.block).find(|r| r.told())
    }

    /// First failure words recorded for `test`, or None when redacted, bare without values, or absent.
    pub(crate) fn failure_line(&self, test: &str) -> Option<String> {
        let bare = |lines: &[String]| {
            lines.len() == 1
                && matches!(
                    lines[0].as_str(),
                    "assertion `left == right` failed"
                        | "assertion `left != right` failed"
                        | "assertion `left matches right` failed"
                        | "assertion failed: `(left == right)`"
                        | "assertion failed: `(left != right)`"
                )
        };
        self.shown.iter().chain(&self.block).find_map(|r| {
            (same(&r.test, test) && r.message.left_out == 0 && !r.message.lines.is_empty() && !bare(&r.message.lines)).then(|| {
                r.message
                    .lines
                    .iter()
                    .map(String::as_str)
                    .chain(r.message.detail.as_deref())
                    .collect::<Vec<_>>()
                    .join("; ")
            })
        })
    }

    /// The first failure whose lines are here, best told first; a bare name when that is all there is.
    pub(crate) fn first(&self) -> Option<Red> {
        let any = |has: fn(&Red) -> bool| self.shown.iter().chain(&self.block).find(|r| has(r) && !r.test.is_empty());
        let mut red = self
            .told()
            .or_else(|| any(|r| r.place.is_some()))
            .or_else(|| any(Red::has_message))
            .cloned()
            .or_else(|| Some(Red { test: self.names.first()?.clone(), ..Red::default() }))?;
        if let Some(block) = self.block.as_ref().filter(|b| same(&b.test, &red.test)) {
            if !red.valued() && !block.message.is_empty() {
                red.message.clone_from(&block.message);
            }
            red.place = red.place.or_else(|| block.place.clone());
        }
        Some(red)
    }

    fn name(&mut self, name: &str) {
        if !name.is_empty() && !self.names.iter().any(|n| same(n, name)) {
            self.names.push(name.to_owned());
        }
    }

    fn show(&mut self, red: Red) {
        self.name(&red.test.clone());
        self.shown.push(red);
    }
}

/// One test under two names: a runner's bare one, or qualified by its package or file.
pub(crate) fn same(a: &str, b: &str) -> bool {
    let within = |long: &str, short: &str| long.strip_suffix(short).is_some_and(|l| l.is_empty() || l.ends_with("::"));
    !a.is_empty() && !b.is_empty() && (within(a, b) || within(b, a))
}

/// Read every failure in `clean` (see `plain`). The job's own checkout path is dropped from places (fab binds it).
pub(crate) fn read(clean: &str) -> Reds {
    let mounts = checkouts(clean);
    let lines: Vec<String> = clean.lines().map(|l| mounts.iter().fold(l.trim_end().to_owned(), |l, m| l.replace(m.as_str(), ""))).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let mut reds = Reds::default();
    let mut loose = Vec::new();
    // Go names a failed test's package after all its failures; cargo's closing list counts only beside its summary.
    let mut unpackaged = Vec::new();
    let cargo = lines.iter().any(|l| l.starts_with("test result:"));
    let (mut listed, mut pending, mut at) = (false, None, 0);
    while at < lines.len() {
        let (line, rest) = (lines[at], &lines[at + 1..]);
        at += 1;
        let bare = line.trim_start();
        if let Some(name) = line.strip_prefix("---- ").and_then(|l| l.strip_suffix(" stdout ----")) {
            let end = rest.iter().position(|l| ["---- ", "failures:", "test result:", "[fab"].iter().any(|p| l.starts_with(p))).unwrap_or(rest.len());
            let (place, message) = rust_body(&rest[..end]);
            reds.show(Red { test: name.to_owned(), place, message });
            at += end;
        } else if let Some((thread, place)) = panicked(line) {
            loose.push(Red { test: thread.to_owned(), place: Some(place.to_owned()), message: message(rest) });
        } else if line == "failures:" {
            listed = cargo;
            continue;
        } else if listed && line.starts_with("    ") && !bare.contains(' ') {
            reds.name(bare);
            continue;
        } else if let Some(name) = line.strip_prefix("test ").and_then(|l| l.strip_suffix(" ... FAILED")).or_else(|| line.strip_suffix(" --- FAILED")) {
            reds.name(name);
        } else if let Some((name, told)) = line.strip_prefix("test ").and_then(|l| l.split_once(" ...")) {
            // --nocapture prints the test's own output between its name and its verdict.
            pending = told.trim().is_empty().then_some(name);
        } else if line == "FAILED" {
            pending.take().into_iter().for_each(|n| reds.name(n));
        } else if line == "ok" {
            pending = None;
        } else if let Some(name) = bare.strip_prefix("--- FAIL: ") {
            let name = name.split_once(" (").map_or(name, |(n, _)| n);
            let (place, message) = go_body(&lines[..at - 1], rest, name);
            // A parent fails with its subtest and says nothing of its own.
            if let Some(parent) = reds.shown.pop_if(|r| r.place.is_none() && name.strip_prefix(r.test.as_str()).is_some_and(|n| n.starts_with('/'))) {
                reds.names.retain(|n| *n != parent.test);
                unpackaged.pop();
            }
            unpackaged.push(name.to_owned());
            reds.show(Red { test: name.to_owned(), place, message });
        } else if let Some((package, _)) = line.strip_prefix("FAIL\t").and_then(|l| l.split_once('\t')).filter(|(p, _)| !p.contains("..")) {
            for bare in unpackaged.drain(..) {
                let full = format!("{package}::{bare}");
                reds.shown.iter_mut().map(|r| &mut r.test).chain(&mut reds.names).filter(|n| **n == bare).for_each(|n| full.clone_into(n));
            }
        } else if let Some(name) = ruled(line) {
            let end = rest.iter().position(|l| ruled(l).is_some() || l.starts_with("====")).unwrap_or(rest.len());
            pytest_body(&rest[..end], name).into_iter().for_each(|r| reds.show(r));
        } else if let Some((node, told)) = line.strip_prefix("FAILED ").filter(|l| l.contains(".py::")).map(|l| l.split_once(" - ").unwrap_or((l, ""))) {
            pytest_name(&mut reds, node, told);
        } else if let Some(name) = unittest(line) {
            let end = rest.iter().position(|l| l.starts_with("====")).unwrap_or(rest.len());
            let (place, message) = traceback(&rest[..end]);
            reds.show(Red { test: name, place, message });
        } else if let Some(name) = vitest(bare) {
            let (place, message) = vitest_body(rest);
            let mut red = Red { test: name.to_owned(), place, message };
            // A vitest message above the FAIL line: vitest's `Failed Tests` banner prints it two lines above the line
            // that names the test. Read it only when it is clearly this failure's own; when the text holds one but two
            // failures stand above it, the note says where the message is instead of "no message".
            if !red.has_message() {
                let fails = lines.iter().filter(|l| vitest(l).is_some()).count();
                match vitest_message(&lines[..at - 1], fails) {
                    Some(message) => red.message = message,
                    None => reds.holds_message |= vitest_message_seen(&lines[..at - 1]),
                }
            }
            reds.show(red);
        } else if let Some(id) = line.strip_prefix(FAB_BLOCK) {
            reds.id.get_or_insert_with(|| id.trim().to_owned());
            reds.block = reds.block.take().or_else(|| block(id, rest));
        }
        listed = listed && line.is_empty();
    }
    panics(&mut reds, loose, &lines);
    reds
}

// A panic outside any captured section: the failing test's own thread first, else the only story there is.
fn panics(reds: &mut Reds, loose: Vec<Red>, lines: &[&str]) {
    let named = |r: &Red| reds.names.contains(&r.test);
    let own: Vec<Red> = loose.iter().filter(|r| named(r)).cloned().collect();
    if !own.is_empty() {
        own.into_iter().for_each(|r| reds.show(r));
    } else if !reds.shown.iter().any(|r| r.place.is_some()) {
        // Another test's panic is not this failure's; a helper thread's is, when only one test failed.
        let helper = |r: &Red| r.test == "<unnamed>" || r.test == "main" || r.test.starts_with("tokio-");
        let only = <[String; 1]>::try_from(reds.names.clone()).ok();
        if let Some(mut red) = loose.into_iter().find(|r| if reds.names.is_empty() { !helper(r) } else { only.is_some() && helper(r) }) {
            red.test = only.map_or(red.test, |[name]| name);
            reds.show(red);
        } else if let Some(at) = lines.iter().position(|l| l.starts_with("panic: ")) {
            // A Go panic ends the run: its message, and the first test file in its stack.
            let place = lines[at..].iter().find_map(|l| go_place(l.split(" +0x").next()?)).map(|(p, _)| p);
            if let Some(test) = reds.names.last().cloned() {
                reds.show(Red { test, place, message: Printed::of([lines[at]], side) });
            }
        }
    }
}

/// Without colour codes and other control bytes, which hide a runner's verdict from every reader here.
pub(crate) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

// fab's own line names where it bound the checkout, both inside the job and on the node.
fn checkouts(text: &str) -> Vec<String> {
    let Some(line) = text.lines().find_map(|l| l.strip_prefix("fabd-node: checkout bound at ")) else { return Vec::new() };
    let mount = line.split_whitespace().next();
    let host = line.split_once("host path ").and_then(|(_, p)| p.split_whitespace().next());
    mount.into_iter().chain(host).filter(|p| p.starts_with('/') && p.len() > 1).map(|p| format!("{p}/")).collect()
}

fn short(line: &str) -> String {
    let line = line.trim();
    match line.char_indices().find(|(at, c)| at + c.len_utf8() > MAX_LINE_BYTES) {
        Some((at, _)) => format!("{}...", &line[..at]),
        None => line.to_owned(),
    }
}

// `file:12` or `file:12:5` with a file extension: the place alone.
fn is_place(word: &str) -> bool {
    let mut parts = word.split(':');
    parts.next().is_some_and(|f| f.contains('.') && !f.contains(' '))
        && parts.next().is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        && parts.all(|n| n.bytes().all(|b| b.is_ascii_digit()))
}

fn panicked(line: &str) -> Option<(&str, &str)> {
    let rest = &line[line.find("thread '")? + "thread '".len()..];
    let (thread, rest) = rest.split_once('\'')?;
    let place = rest.split_once("panicked at ")?.1.trim_end_matches(':');
    is_place(place).then_some((thread, place))
}

// The lines under a panic header: its message, then both sides of a comparison. A filter leaves another line there, such
// as a test's name from cargo's closing list.
fn message(rest: &[&str]) -> Printed {
    let noise = |l: &str| {
        ["note: ", "stack backtrace", "test ", "thread '", "failures:", "FAILED", "error: ", "fab: ", "fabd-node: ", "---- ", "---", "[fab"]
            .iter()
            .any(|p| l.starts_with(p))
    };
    let body: Vec<&str> = rest.iter().take(MAX_BODY_LINES).take_while(|l| !noise(l)).copied().collect();
    let listed = |l: &str| l.starts_with("    ") && l.contains("::") && !l.trim().contains(' ');
    if body.first().is_none_or(|l| l.trim().is_empty() || listed(l)) {
        return Printed::default();
    }
    Printed::of(body, side)
}

fn rust_body(section: &[&str]) -> (Option<String>, Printed) {
    if let Some((at, (_, place))) = section.iter().enumerate().find_map(|(at, l)| Some((at, panicked(l)?))) {
        return (Some(place.to_owned()), message(&section[at + 1..]));
    }
    // A test that returned Err has no line of its own.
    (None, Printed::of(section.iter().copied().skip_while(|l| !l.starts_with("Error: ")), side))
}

fn go_place(line: &str) -> Option<(String, &str)> {
    let line = line.trim_start();
    let at = line.find(".go:")? + ".go:".len();
    let digits = line[at..].bytes().take_while(u8::is_ascii_digit).count();
    let (place, told) = line.split_at(at + digits);
    (is_place(place) && place.contains("_test.go:")).then(|| (place.to_owned(), told.trim_start_matches(':').trim()))
}

// Go prints a test's lines under its verdict, or above it with -v.
fn go_body(before: &[&str], rest: &[&str], name: &str) -> (Option<String>, Printed) {
    let edge = |l: &&&str| {
        let l = l.trim_start();
        !(l.starts_with("--- ") || l.starts_with("=== ") || l.starts_with("FAIL") || l.starts_with("ok ") || l.starts_with("[fab"))
    };
    let under: Vec<&str> = rest.iter().take(MAX_BODY_LINES).take_while(edge).copied().collect();
    let started = before.iter().rposition(|l| l.starts_with("=== ") && l.ends_with(name));
    let above = started.map_or(&[][..], |at| &before[at + 1..]);
    let above: Vec<&str> = above.iter().take_while(edge).copied().collect();
    for body in [under, above] {
        if let Some((at, (place, told))) = body.iter().enumerate().find_map(|(at, l)| Some((at, go_place(l)?))) {
            let more = body[at + 1..].iter().take_while(|l| go_place(l).is_none()).map(|l| l.trim());
            let quiet = |l: &&str| !l.starts_with("Error Trace:");
            return (Some(place), Printed::of(std::iter::once(told).chain(more).filter(quiet), changed));
        }
    }
    (None, Printed::default())
}

// `____ TestA.test_b ____`, pytest's header over one failure.
fn ruled(line: &str) -> Option<&str> {
    let name = line.strip_prefix("___")?.strip_suffix("___")?.trim_matches('_').trim();
    (!name.is_empty() && !name.contains(' ')).then_some(name)
}

fn pytest_body(section: &[&str], name: &str) -> Option<Red> {
    let place = section.iter().rev().find_map(|l| {
        let (place, told) = l.split_once(": ").or_else(|| Some((l.strip_suffix(':')?, "")))?;
        (place.contains(".py:") && is_place(place) && !told.contains(' ')).then_some(place)
    })?;
    let told = section.iter().filter_map(|l| l.strip_prefix("E  "));
    let file = place.split(':').next()?;
    Some(Red { test: format!("{file}::{}", name.replace('.', "::")), place: Some(place.to_owned()), message: Printed::of(told, changed) })
}

// pytest's closing line has the node id its header only half names.
fn pytest_name(reds: &mut Reds, node: &str, told: &str) {
    let test = node.split_once("::").map_or(node, |(_, t)| t);
    let same = |n: &str| n.split_once("::").is_some_and(|(_, t)| t == test);
    if let Some(red) = reds.shown.iter_mut().find(|r| same(&r.test)) {
        let old = std::mem::replace(&mut red.test, node.to_owned());
        reds.names.iter_mut().filter(|n| **n == old).for_each(|n| node.clone_into(n));
    } else {
        reds.show(Red { test: node.to_owned(), place: None, message: Printed::of([told], side) });
    }
}

// `FAIL: test_x (pkg.Class.test_x)`.
fn unittest(line: &str) -> Option<String> {
    let rest = line.strip_prefix("FAIL: ").or_else(|| line.strip_prefix("ERROR: "))?;
    let (test, class) = rest.split_once(" (")?;
    let class = class.split_once(')')?.0;
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.".contains(&b));
    (plain(test) && plain(class)).then(|| if class.ends_with(test) { class.to_owned() } else { format!("{class}.{test}") })
}

fn traceback(section: &[&str]) -> (Option<String>, Printed) {
    let frame = |l: &str| {
        let (file, rest) = l.trim_start().strip_prefix("File \"")?.split_once("\", line ")?;
        Some(format!("{file}:{}", rest.split(',').next()?))
    };
    let Some(at) = section.iter().rposition(|l| frame(l).is_some()) else { return (None, Printed::default()) };
    let told = section[at + 1..].iter().copied().skip_while(|l| l.starts_with(' ')).take_while(|l| !l.starts_with("---"));
    (frame(section[at]), Printed::of(told, changed))
}

/// `FAIL  file.test.ts > suite > title`, with vitest's project word before the file dropped: the test as the debugger takes it.
pub(crate) fn vitest(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("FAIL ")?.trim_start();
    let is_file = |w: &str| [".test.", ".spec."].iter().any(|m| w.contains(m));
    let start = rest.split(' ').take(4).scan(0, |at, w| { let here = *at; *at += w.len() + 1; Some((here, w)) }).find(|(_, w)| is_file(w))?.0;
    let name = rest[start..].trim_end();
    Some(name.split_once(" [ ").map_or(name, |(file, _)| file))
}

/// The message above a vitest FAIL line, when it is clearly that failure's own: an `AssertionError:` line at most
/// [`VITEST_ABOVE_LINES`] lines above the FAIL, with no other FAIL between. Only `AssertionError:` counts above: a bare
/// `Error:` line above a FAIL may be a passing test's `console.error`, not this failure's message. `lines` holds the
/// lines ABOVE the FAIL line (the FAIL line itself is not in them); `fails` counts the FAIL lines in the whole text.
/// `None` when the text holds none, or holds one whose owner is not clear (two failures above one message).
fn vitest_message(lines: &[&str], fails: usize) -> Option<Printed> {
    let between = &lines[lines.len().saturating_sub(VITEST_ABOVE_LINES)..];
    let found: Vec<_> = between.iter().copied().filter(|l| l.trim().starts_with("AssertionError:")).collect();
    match found.len() {
        // One message, and this is the only FAIL line in the text: it is this failure's own.
        1 if fails == 1 => Some(Printed::of([found[0]], side)),
        // None, or two failures above one message: not read as its own.
        _ => None,
    }
}

/// Whether the lines above hold a vitest message line at all, whatever its distance. A bare `Error:` does not count:
/// above a FAIL line it may be a passing test's `console.error`, not this failure's message.
fn vitest_message_seen(lines: &[&str]) -> bool {
    lines.iter().any(|l| l.trim().starts_with("AssertionError:"))
}

// The error under one or more FAIL lines, the first changed lines of its diff, and the first frame in a test file.
fn vitest_body(rest: &[&str]) -> (Option<String>, Printed) {
    let body = rest.iter().skip_while(|l| vitest(l).is_some()).take(MAX_BODY_LINES);
    let body: Vec<&str> = body.take_while(|l| vitest(l).is_none() && !l.starts_with("⎯⎯") && !l.starts_with("[fab")).copied().collect();
    let Some(head) = body.iter().position(|l| !l.is_empty()).filter(|&at| body[at].contains("rror: ") || body[at].contains("rror") && body[at].ends_with(':')) else {
        return (None, Printed::default());
    };
    let frames = || body.iter().filter_map(|l| l.trim_start().strip_prefix("❯ ")?.split(' ').rfind(|w| is_place(w.trim_matches(|c| c == '(' || c == ')'))));
    let place = frames().find(|p| p.contains(".test.") || p.contains(".spec.")).or_else(|| frames().next());
    // Under the first frame stands the test's own source, which nothing printed.
    let told = body[head..].iter().copied().take_while(|l| !l.trim_start().starts_with("❯ "));
    (place.map(|p| p.trim_matches(|c| c == '(' || c == ')').to_owned()), Printed::of(told, changed))
}

// fab's own answer under its selector line: stopped in a debugger, or failed, read from the binary alone. A stop at the first body line says the test passed alone: no failing place.
fn block(id: &str, rest: &[&str]) -> Option<Red> {
    let said = rest.first()?.strip_prefix("pa debug: ")?;
    let place = said.strip_prefix("stopped at ").or_else(|| said.strip_prefix("failed at "))?.split_once(" (").filter(|(_, why)| !why.contains("first body line"))?.0;
    let body = || rest[1..].iter().take_while(|l| l.starts_with("  ")).map(|l| l.trim());
    let failed = Printed::of(body().filter_map(|l| l.strip_prefix("failed: ")).flat_map(|l| l.split("; ")), side);
    let operands = || Printed::of(body().take(1).filter(|l| !["locals:", "ran:", "more:", "why:", "from ", "called from "].iter().any(|p| l.starts_with(p))), side);
    Some(Red { test: id.trim().to_owned(), place: Some(place.to_owned()), message: if failed.is_empty() { operands() } else { failed } })
}
