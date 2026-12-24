//! What a failed test run says about its first failure: the test, the line, the message and both values, read from the
//! runner's own text (cargo, go, pytest, unittest, vitest) or from the block fab's failure_debug.sh prints after it.

// A message is quoted, never the whole diff: the note must stay shorter than reading the log again.
const MAX_MESSAGE_LINES: usize = 4;
const MAX_LINE_CHARS: usize = 220;
// How far below its header a failure's own lines may start (a long custom message before left/right, a vitest diff).
const MAX_BODY_LINES: usize = 60;
const FAB_BLOCK: &str = "[fab.test.failure_debug] ";

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Red {
    pub(crate) test: String,
    pub(crate) place: Option<String>,
    pub(crate) message: Vec<String>,
}

impl Red {
    /// Test, place and message, with both sides where the message compares two.
    pub(crate) fn told(&self) -> bool {
        !self.test.is_empty() && self.place.is_some() && self.has_message()
    }

    /// A message that names a comparison without its two values.
    fn lacks_sides(&self) -> bool {
        let has = |side: &str| self.message.iter().any(|l| l.contains(side));
        self.message.first().is_some_and(|l| l.starts_with("assertion `left ") || l.starts_with("assertion failed: `(left "))
            && !(has("left:") && has("right:"))
    }

    /// Whether the runner's words are here, not only a name or a header.
    pub(crate) fn has_message(&self) -> bool {
        !self.message.is_empty() && !self.lacks_sides()
    }

    /// Whether the message holds what the run saw, not only the asserted source text.
    pub(crate) fn valued(&self) -> bool {
        let bare = |l: &String| ["assertion failed: ", "assert "].iter().any(|p| l.starts_with(p)) && !l.contains("==");
        !self.message.is_empty() && !self.lacks_sides() && !(self.message.len() == 1 && self.message.iter().all(bare))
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
}

impl Reds {
    pub(crate) fn told(&self) -> Option<&Red> {
        self.shown.iter().chain(&self.block).find(|r| r.told())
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
            reds.show(Red { test: name.to_owned(), place, message });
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
                reds.show(Red { test, place, message: vec![short(lines[at])] });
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
    match line.char_indices().nth(MAX_LINE_CHARS) {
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
fn message(rest: &[&str]) -> Vec<String> {
    let noise = |l: &str| {
        ["note: ", "stack backtrace", "test ", "thread '", "failures:", "FAILED", "error: ", "fab: ", "fabd-node: ", "---- ", "---", "[fab"]
            .iter()
            .any(|p| l.starts_with(p))
    };
    let body: Vec<&str> = rest.iter().take(MAX_BODY_LINES).take_while(|l| !noise(l)).copied().collect();
    let side = |l: &&&str| ["left:", "right:"].iter().any(|s| l.trim_start().starts_with(s));
    let listed = |l: &str| l.starts_with("    ") && l.contains("::") && !l.trim().contains(' ');
    let Some(head) = body.first().filter(|l| !l.trim().is_empty() && !listed(l)) else { return Vec::new() };
    let sides: Vec<&&str> = body[1..].iter().filter(side).take(2).collect();
    let more = body[1..].iter().take_while(|l| !l.trim().is_empty()).filter(|l| !side(l)).take(MAX_MESSAGE_LINES - 1 - sides.len());
    std::iter::once(head).chain(more).chain(sides).map(|l| short(l)).collect()
}

fn rust_body(section: &[&str]) -> (Option<String>, Vec<String>) {
    if let Some((at, (_, place))) = section.iter().enumerate().find_map(|(at, l)| Some((at, panicked(l)?))) {
        return (Some(place.to_owned()), message(&section[at + 1..]));
    }
    // A test that returned Err has no line of its own.
    (None, section.iter().filter(|l| l.starts_with("Error: ")).take(1).map(|l| short(l)).collect())
}

fn go_place(line: &str) -> Option<(String, &str)> {
    let line = line.trim_start();
    let at = line.find(".go:")? + ".go:".len();
    let digits = line[at..].bytes().take_while(u8::is_ascii_digit).count();
    let (place, told) = line.split_at(at + digits);
    (is_place(place) && place.contains("_test.go:")).then(|| (place.to_owned(), told.trim_start_matches(':').trim()))
}

// Go prints a test's lines under its verdict, or above it with -v.
fn go_body(before: &[&str], rest: &[&str], name: &str) -> (Option<String>, Vec<String>) {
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
            let quiet = |l: &&str| !l.is_empty() && !l.starts_with("Error Trace:");
            return (Some(place), std::iter::once(told).chain(more).filter(quiet).take(MAX_MESSAGE_LINES).map(short).collect());
        }
    }
    (None, Vec::new())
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
    let told = section.iter().filter_map(|l| l.strip_prefix("E  ")).filter(|l| !l.trim().is_empty());
    let file = place.split(':').next()?;
    Some(Red { test: format!("{file}::{}", name.replace('.', "::")), place: Some(place.to_owned()), message: told.take(MAX_MESSAGE_LINES).map(short).collect() })
}

// pytest's closing line has the node id its header only half names.
fn pytest_name(reds: &mut Reds, node: &str, told: &str) {
    let test = node.split_once("::").map_or(node, |(_, t)| t);
    let same = |n: &str| n.split_once("::").is_some_and(|(_, t)| t == test);
    if let Some(red) = reds.shown.iter_mut().find(|r| same(&r.test)) {
        let old = std::mem::replace(&mut red.test, node.to_owned());
        reds.names.iter_mut().filter(|n| **n == old).for_each(|n| node.clone_into(n));
    } else {
        reds.show(Red { test: node.to_owned(), place: None, message: Some(told).filter(|t| !t.is_empty()).map(short).into_iter().collect() });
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

fn traceback(section: &[&str]) -> (Option<String>, Vec<String>) {
    let frame = |l: &str| {
        let (file, rest) = l.trim_start().strip_prefix("File \"")?.split_once("\", line ")?;
        Some(format!("{file}:{}", rest.split(',').next()?))
    };
    let Some(at) = section.iter().rposition(|l| frame(l).is_some()) else { return (None, Vec::new()) };
    let told = section[at + 1..].iter().skip_while(|l| l.starts_with(' ')).take_while(|l| !l.is_empty() && !l.starts_with("---"));
    (frame(section[at]), told.take(MAX_MESSAGE_LINES).map(|l| short(l)).collect())
}

/// `FAIL  file.test.ts > suite > title`, with vitest's project word before the file dropped: the test as the debugger takes it.
pub(crate) fn vitest(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("FAIL ")?.trim_start();
    let is_file = |w: &str| [".test.", ".spec."].iter().any(|m| w.contains(m));
    let start = rest.split(' ').take(4).scan(0, |at, w| { let here = *at; *at += w.len() + 1; Some((here, w)) }).find(|(_, w)| is_file(w))?.0;
    let name = rest[start..].trim_end();
    Some(name.split_once(" [ ").map_or(name, |(file, _)| file))
}

// The error under one or more FAIL lines, the first changed lines of its diff, and the first frame in a test file.
fn vitest_body(rest: &[&str]) -> (Option<String>, Vec<String>) {
    let body = rest.iter().skip_while(|l| vitest(l).is_some()).take(MAX_BODY_LINES);
    let body: Vec<&str> = body.take_while(|l| vitest(l).is_none() && !l.starts_with("⎯⎯") && !l.starts_with("[fab")).copied().collect();
    let Some(head) = body.iter().position(|l| !l.is_empty()).filter(|&at| body[at].contains("rror: ") || body[at].contains("rror") && body[at].ends_with(':')) else {
        return (None, Vec::new());
    };
    let frames = || body.iter().filter_map(|l| l.trim_start().strip_prefix("❯ ")?.split(' ').rfind(|w| is_place(w.trim_matches(|c| c == '(' || c == ')'))));
    let place = frames().find(|p| p.contains(".test.") || p.contains(".spec.")).or_else(|| frames().next());
    let changed = |sign: &'static str| body[head + 1..].iter().find(move |l| l.starts_with(sign) && !matches!(**l, "- Expected" | "+ Received") && l.len() > 4);
    let told = std::iter::once(&body[head]).chain(changed("- ")).chain(changed("+ "));
    (place.map(|p| p.trim_matches(|c| c == '(' || c == ')').to_owned()), told.map(|l| short(l)).collect())
}

// fab's own answer under its selector line: stopped in a debugger, or failed, read from the binary alone. A stop at the first body line says the test passed alone: no failing place.
fn block(id: &str, rest: &[&str]) -> Option<Red> {
    let said = rest.first()?.strip_prefix("pa debug: ")?;
    let place = said.strip_prefix("stopped at ").or_else(|| said.strip_prefix("failed at "))?.split_once(" (").filter(|(_, why)| !why.contains("first body line"))?.0;
    let body = || rest[1..].iter().take_while(|l| l.starts_with("  ")).map(|l| l.trim());
    let failed: Vec<String> = body().filter_map(|l| l.strip_prefix("failed: ")).flat_map(|l| l.split("; ")).map(short).take(MAX_MESSAGE_LINES).collect();
    let operands = || body().take(1).filter(|l| !["locals:", "ran:", "more:", "why:", "from ", "called from "].iter().any(|p| l.starts_with(p))).map(short).collect();
    Some(Red { test: id.trim().to_owned(), place: Some(place.to_owned()), message: if failed.is_empty() { operands() } else { failed } })
}
