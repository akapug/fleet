
use crate::cure_fab::{git, text_at, LandRed};
use crate::cure_judge::is_test_path;
use crate::fire_cure::{grep_at, MANY_ERRORS};
use std::path::Path;


/// About five thousand tokens at the 3.2 characters a token the first live cures measured.
const CONTEXT_CHARS: usize = 15_000;
const FAILURE_CHARS: usize = 4000;
const OTHER_CHARS: usize = 500;
/// The least room the lane's diff gets, however long the rest is; it takes all that CONTEXT_CHARS leaves.
const DIFF_CHARS: usize = 3500;
const WINDOWS_CHARS: usize = 4000;
const PURPOSE_CHARS: usize = 2400;
const TEST_CHARS: usize = 3000;
/// What the names of the reds get in the request, and how many of them are asked for their file: one change that
/// kept the front from starting made 644 tests red.
const IDS_CHARS: usize = 2400;
const IDS_READ: usize = 40;
const WINDOW_LINES: usize = 25;
/// What a red of the compiler gets for all its places: about 6,500 tokens.
const ERRORS_CHARS: usize = 24_000;
/// The most files shown a window of, each its share of WINDOWS_CHARS.
const WINDOWS: usize = 4;

pub(crate) fn cap(text: &str, n: usize) -> String {
    if text.len() <= n {
        return text.to_owned();
    }
    let mut end = n;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... cut at {n} chars]", &text[..end])
}

pub(crate) fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
}

/// The files (and lines) the red ids name, resolved against the tip: a lane-changed file first, then any file the
/// tip holds; then those the red's own message `said` names, its panic's file and line first. A clippy id or a panic names
/// a path relative to `rust/` or under a node's build root; a ledger id trails its row key. A runner file every crate has
/// is no file of the red's unless a line in it is named; a lib test's id names its crate, whose file for the id's module is
/// taken last.
pub fn named_paths(ids: &[String], said: &str, changed: &[String], at_tip: &dyn Fn(&str) -> bool) -> Vec<(String, Option<usize>)> {
    let mut out: Vec<(String, Option<usize>)> = Vec::new();
    // A word of the message that reads as a file: it holds a folder and its last name an extension.
    let words = said
        .split_whitespace()
        .map(|w| w.trim_start_matches(|c: char| !is_path_char(c)).trim_end_matches(['.', ',', ';']))
        .filter(|w| w.split(':').next().is_some_and(|p| p.rsplit_once('/').is_some_and(|(_, name)| name.contains('.'))))
        .take(24);
    // `fleetd_seats:src/lib.rs::duty::...` is crate fleetd-seats.
    let crate_dir = |id: &str| {
        let name = id.split(':').next().filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))?;
        let dir = format!("rust/crates/{}", name.replace('_', "-"));
        at_tip(&format!("{dir}/Cargo.toml")).then_some(dir)
    };
    let mut modules = Vec::new();
    for (k, id) in ids.iter().map(String::as_str).chain(words).enumerate() {
        let parts: Vec<&str> = id.split(':').collect();
        let own = if k < ids.len() { crate_dir(id) } else { None };
        if let (Some(dir), Some((_, name))) = (&own, id.split_once("::")) {
            let mods: Vec<&str> = name.split("::").collect();
            let held = (1..mods.len()).rev().map(|n| mods[..n].join("/")).find_map(|m| {
                [format!("{dir}/src/{m}.rs"), format!("{dir}/src/{m}/mod.rs")].into_iter().find(|p| at_tip(p))
            });
            modules.extend(held.map(|p| (p, None)));
        }
        for (i, part) in parts.iter().enumerate() {
            let word: String = part.chars().take_while(|c| is_path_char(*c)).collect();
            if !(word.contains('/') || word.contains('.')) {
                continue;
            }
            let word = match word.find("rust/crates/") {
                Some(k) => word[k..].to_owned(),
                None => word.trim_start_matches('/').to_owned(),
            };
            // A key glued to a file (ledger/divergences.jsonl_'row'): cut back to the end of the last extension.
            let mut tries = vec![word.clone()];
            if let Some(dot) = word.rfind('.') {
                if let Some(e) = word[dot + 1..].find(|c: char| !c.is_ascii_alphanumeric()) {
                    tries.push(word[..dot + 1 + e].to_owned());
                }
            }
            let line = parts.get(i + 1).and_then(|n| n.trim().parse::<usize>().ok());
            if line.is_none() && shared_file(word.rsplit('/').next().unwrap_or_default()) {
                continue;
            }
            let found = tries.iter().find_map(|t| {
                own.as_ref()
                    .map(|dir| format!("{dir}/{t}"))
                    .filter(|p| at_tip(p))
                    .or_else(|| changed.iter().find(|c| *c == t || c.ends_with(&format!("/{t}"))).cloned())
                    .or_else(|| at_tip(t).then(|| t.clone()))
                    .or_else(|| {
                        let r = format!("rust/{t}");
                        at_tip(&r).then_some(r)
                    })
            });
            if let Some(path) = found {
                if !out.iter().any(|(p, l)| *p == path && *l == line) {
                    out.push((path, line));
                }
            }
        }
    }
    for held in modules {
        if !out.iter().any(|(p, _)| *p == held.0) {
            out.push(held);
        }
    }
    out
}

/// The lane's changed files, the likeliest cause of the red first: the files it names, then the first one's folder, its
/// crate, the crates that crate depends on (`manifest` is its Cargo.toml), the rest; a test after every source.
fn nearest(changed: &[String], named: &[String], manifest: &str) -> Vec<String> {
    let crate_of = |p: &str| p.strip_prefix("rust/crates/").and_then(|r| r.split('/').next()).map(str::to_owned);
    let first = named.first().map(String::as_str).unwrap_or_default();
    let folder = first.rsplit_once('/').map(|(dir, _)| format!("{dir}/")).unwrap_or_default();
    let mut out = changed.to_vec();
    out.sort_by_key(|p| {
        let of = crate_of(p);
        let far = if named.contains(p) {
            0
        } else if !folder.is_empty() && p.starts_with(&folder) {
            1
        } else if of.is_some() && of == crate_of(first) {
            2
        } else if of.is_some_and(|c| manifest.lines().any(|l| l.split([' ', '=', '.']).next() == Some(c.as_str()))) {
            3
        } else {
            4
        };
        (is_test_path(p), far)
    });
    out
}

/// The lane's diff in `files`, whole file by file while it fits `most`, no file over half of it; then the names of
/// those cut or left out, so the model knows what it has not read.
pub(crate) fn lane_diff(repo: &Path, from: &str, tip: &str, files: &[String], most: usize) -> String {
    let (mut out, mut unread) = (String::new(), Vec::new());
    for path in files {
        let left = most.saturating_sub(out.len()).min(most / 2);
        let diff = if left < 400 { String::new() } else { git(repo, &["diff", "-U3", from, tip, "--", path], &[]).unwrap_or_default() };
        if diff.is_empty() || diff.len() > left {
            unread.push(path.as_str());
        }
        if !diff.is_empty() {
            out.push_str(&cap(&diff, left));
            out.push('\n');
        }
    }
    if !unread.is_empty() {
        out.push_str(&format!("Changed files not shown, or cut above: {}\n", cap(&unread.join(", "), 1200)));
    }
    out
}

/// A line that says something passed: never a failure, whoever printed it.
fn passing(line: &str) -> bool {
    let t = line.trim();
    t.ends_with("... ok") || ["ok ", "ok\t", "PASS", "test result: ok"].iter().any(|p| t.starts_with(p))
}

/// A crate's one test binary or a module root: a name every crate has, so it names no red and no file.
fn shared_file(name: &str) -> bool {
    matches!(name, "mod.rs" | "lib.rs" | "main.rs") || (name.starts_with("suite") && name.ends_with(".rs"))
}

/// A compile error on one line, as the landing engine asks for it: `FILE:LINE:COLUMN: error[E0063]: ...`.
pub(crate) fn short_error(line: &str) -> bool {
    line.split_once(": error").is_some_and(|(at, said)| at.contains(".rs:") && !at.contains(' ') && said.starts_with(['[', ':']))
}

/// One failure in a gate's log: how much it says of the red (0 the red itself, 1 another failure's own message, 2 a panic
/// no test's block holds, 3 a line that only says something failed) and its text.
pub(crate) struct Failure {
    rank: u8,
    pub(crate) text: String,
}

/// Each Go test that failed, with what it said: that stands between its RUN line and the line that says it failed,
/// and the landing engine sets "| " before each line of a batch.
fn go_failures(lines: &[&str], tests: &[&str]) -> Vec<Failure> {
    let bare = |l: &str| l.strip_prefix("| ").unwrap_or(l).to_owned();
    let failed: Vec<(usize, String)> = lines.iter().enumerate().filter_map(|(k, l)| Some((k, bare(l).strip_prefix("--- FAIL: ")?.split(' ').next()?.to_owned()))).collect();
    let red = |name: &str| tests.contains(&name);
    let mut out = Vec::new();
    for (k, test) in &failed {
        // The parts of a red test are told with it.
        if test.match_indices('/').any(|(at, _)| red(&test[..at])) {
            continue;
        }
        let begins = |l: &str| bare(l).strip_prefix("=== RUN").is_some_and(|l| l.trim() == test);
        let from = lines[..*k].iter().rposition(|l| begins(l)).unwrap_or(k.saturating_sub(12)) + 1;
        let to = (k + 1..lines.len()).find(|&n| !bare(lines[n]).starts_with(' ')).unwrap_or(lines.len());
        let said = || lines[from..*k].iter().chain(&lines[k + 1..to]).map(|l| bare(l)).filter(|l| !l.trim().is_empty() && !l.starts_with("=== ") && !l.trim_start().starts_with("--- PASS"));
        // What a test says by its own hand is set in; the rest is what it printed.
        let own: Vec<String> = said().filter(|l| l.starts_with("    ")).collect();
        let said = if own.is_empty() { said().collect() } else { own }.join("\n");
        // A Go test says the first fault first, a script of another language its cause at the end.
        let said = if test.contains('/') { said[(said.len().saturating_sub(2000)..=said.len()).find(|&i| said.is_char_boundary(i)).unwrap_or(0)..].to_owned() } else { cap(&said, 2000) };
        out.push(Failure { rank: u8::from(!red(test)), text: format!("{}\n{said}", bare(lines[*k])) });
    }
    out
}

/// Where a test stands: libtest and Go ids name it last.
fn test_place(repo: &Path, tip: &str, id: &str) -> Option<(String, usize)> {
    let name = id.rsplit("::").next().filter(|n| n.len() >= 3 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))?;
    // fail-open-allow: a test that is not found is not shown
    let hits = git(repo, &["grep", "-n", "-E", &format!("(fn|func) {name}\\b"), tip, "--", "*.rs", "*.go"], &[]).ok()?;
    // <tip>:<path>:<line>:<text>
    let mut f = hits.lines().next()?.splitn(4, ':').skip(1);
    Some((f.next()?.to_owned(), f.next()?.parse().ok()?))
}

/// What a test says of itself: the comment that stands above it. Empty where there is none.
pub(crate) fn guards(repo: &Path, tip: &str, id: &str) -> String {
    let Some((text, line)) = test_place(repo, tip, id).and_then(|(path, line)| Some((text_at(repo, tip, &path)?, line))) else { return String::new() };
    let above: Vec<&str> = text.lines().take(line.saturating_sub(1)).map(str::trim).collect();
    let mut said: Vec<&str> = above.iter().rev().take_while(|l| l.starts_with("//") || l.starts_with("#[")).filter(|l| l.starts_with("//")).map(|l| l.trim_start_matches('/').trim()).collect();
    said.reverse();
    cap(&said.join(" "), 600)
}

/// What the log says failed, the red's own message first. A failure is a test's `---- <name> stdout ----` block from
/// just before its panic, a check's or a gate's FAIL line with its findings, a panic outside a block, a compile error, or
/// a bare FAILED line; it is the red's own when it names the test, the file (never a runner every crate has) or the
/// check the red id names. A passing line is in none.
pub(crate) fn failures(log: &str, ids: &[String]) -> Vec<Failure> {
    let lines: Vec<&str> = log.lines().collect();
    // Letters, digits and _ only, so a staging id's joined words meet the words its FAIL line prints.
    let plain = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect::<String>();
    let tests: Vec<&str> = ids.iter().filter_map(|id| id.split_once("::").map(|(_, name)| name)).collect();
    let needles: Vec<String> = ids
        .iter()
        .flat_map(|id| {
            let last = id.rsplit("::").next().unwrap_or(id).rsplit('/').next().unwrap_or(id);
            let file = id.split(':').filter_map(|p| p.rsplit('/').next()).find(|f| f.contains('.') && !shared_file(f));
            [(!id.contains("::") || id.starts_with("suite:")).then_some(last), file].into_iter().flatten().map(plain).collect::<Vec<_>>()
        })
        .filter(|n| n.len() >= 6 && !n.starts_with("part_"))
        .collect();
    let block = |l: &str| l.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")).map(str::to_owned);
    let starts = |l: &str| -> Option<u8> {
        let t = l.trim_start();
        if passing(l) {
            None
        } else if block(l).is_some() || t.starts_with("FAIL ") {
            Some(1)
        } else if l.contains("panicked at") {
            Some(2)
        } else if short_error(l) {
            Some(1)
        } else if ["error: test failed", "error: could not compile"].iter().any(|p| t.starts_with(p)) || l.contains("FAILED") || l.ends_with(" failed:") {
            Some(3)
        } else {
            (l.starts_with("error[") || l.starts_with("error:")).then_some(1)
        }
    };
    let mut out = go_failures(&lines, &tests);
    // The landing engine's runs print a failed test's beginning apart from the output's end, so one test can stand there twice.
    let mut told: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(mut rank) = starts(lines[i]) else {
            i += 1;
            continue;
        };
        let name = block(lines[i]);
        // A block runs to the next one or the runner's own list; any other failure to the next, or twelve lines on.
        let most = if name.is_some() { lines.len() } else { (i + if rank == 3 || short_error(lines[i]) { 1 } else { 12 }).min(lines.len()) };
        let end = (i + 1..most)
            .find(|&k| match name {
                Some(_) => lines[k] == "failures:" || block(lines[k]).is_some(),
                None => starts(lines[k]).is_some(),
            })
            .unwrap_or(most);
        let panic = (i..end).find(|&k| lines[k].contains("panicked at"));
        if let Some(name) = name.as_ref().filter(|_| panic.is_some()) {
            if told.contains(name) {
                i = end;
                continue;
            }
            told.push(name.clone());
        }
        let mut kept = vec![lines[i]];
        // What the test printed before its panic is worth its last lines, not its first.
        let from = panic.filter(|_| name.is_some()).map_or(i + 1, |p| p.saturating_sub(4).max(i + 1));
        kept.extend(lines[from..end].iter().copied().filter(|l| !passing(l) && !l.trim().is_empty()).take(40));
        let own = match &name {
            Some(name) => tests.iter().any(|t| t == name),
            None => rank < 3 && kept.iter().any(|l| needles.iter().any(|n| plain(l).contains(n.as_str()))),
        };
        if own {
            rank = 0;
        }
        out.push(Failure { rank, text: kept.join("\n") });
        i = end;
    }
    out.sort_by_key(|f| f.rank);
    out
}

/// The failing job's failures as the model reads them ([`failures`]), the red's own first and each within its share, so
/// no later failure and no long one pushes the red's message out; the log's end when none reads.
pub(crate) fn shown(found: &[Failure], log: &str) -> String {
    if found.is_empty() {
        let start = log.len().saturating_sub(3000);
        let start = (start..log.len()).find(|i| log.is_char_boundary(*i)).unwrap_or(log.len());
        return log[start..].lines().filter(|l| !passing(l) && !l.starts_with("fabd-node: ")).collect::<Vec<_>>().join("\n");
    }
    let own = found.iter().filter(|f| f.rank == 0).count().max(1);
    let each = (FAILURE_CHARS / own).clamp(600, 2000);
    // Beside the red's own message another one is a hint: a sister test at times says the cause in words, but it is not what is asked.
    let room = |f: &Failure| if f.rank > 0 && found[0].rank == 0 { OTHER_CHARS } else { each };
    cap(&found.iter().map(|f| cap(&f.text, room(f))).collect::<Vec<_>>().join("\n...\n"), FAILURE_CHARS)
}

/// The red's own message; with no red itemized, the failure that says the most.
fn message(found: &[Failure], log: Option<&str>) -> String {
    let said: Vec<&str> = found.iter().filter(|f| f.rank == found[0].rank && f.rank < 3).take(3).map(|f| f.text.as_str()).collect();
    // A script's own runner prints its message before the line that says it failed: then the end of the log is the message.
    if let Some(log) = log.filter(|_| found.iter().all(|f| f.rank == 3)) { format!("{}\n{}", said.join("\n"), shown(&[], log)) } else { said.join("\n") }
}

const ERRORS_DIFF_CHARS: usize = 8000;

/// Every place the compiler names, by file, each with the lines a cure there needs: more above, where the thing is bound, than
/// below. Narrowed until all of them fit in `most`. Empty when the compiler named none.
fn error_places(log: &str, most: usize, read: &dyn Fn(&str) -> Option<String>) -> String {
    let mut files: Vec<(String, Vec<usize>)> = Vec::new();
    for l in log.lines().filter(|l| short_error(l)) {
        let mut at = l.split(':');
        let (Some(path), Some(line)) = (at.next(), at.next().and_then(|n| n.parse::<usize>().ok())) else { continue };
        let path = if path.starts_with("rust/") { path.to_owned() } else { format!("rust/{path}") };
        match files.iter_mut().find(|(p, _)| *p == path) {
            Some((_, lines)) => lines.push(line),
            None => files.push((path, vec![line])),
        }
    }
    let texts: Vec<(String, Vec<usize>, String)> = files.into_iter().filter_map(|(p, lines)| read(&p).map(|t| (p, lines, t))).collect();
    let mut out = String::new();
    for (above, below) in [(14, 4), (14, 1), (8, 1), (3, 1), (0, 0)] {
        out.clear();
        for (path, lines, text) in &texts {
            out.push_str(&format!("--- {path} at the tip, errors at {} ---\n", lines.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")));
            let mut before = false;
            for (k, line) in text.lines().enumerate().map(|(k, l)| (k + 1, l)) {
                let near = lines.iter().any(|&e| k + above >= e && k <= e + below);
                if near {
                    out.push_str(&format!("{k}: {line}\n"));
                } else if before {
                    out.push_str("...\n");
                }
                before = near;
            }
        }
        if out.len() <= most {
            break;
        }
    }
    cap(&out, most)
}

/// The structs a compile error says a field is missing in and the functions it says are called with too few or too many arguments,
/// each where it is declared: a cure there needs the type.
fn declared(log: &str, find: &dyn Fn(&str) -> String, read: &dyn Fn(&str) -> Option<String>) -> String {
    let mut names: Vec<String> = Vec::new();
    for l in log.lines().filter(|l| short_error(l)) {
        let name = l.split_once("in initializer of `").and_then(|(_, n)| n.split('`').next()).and_then(|n| n.rsplit("::").next()).and_then(|n| n.split('<').next());
        let named = name.map(|n| format!("struct {n}")).or_else(|| {
            // The compiler points at the call's first letter and names no function.
            let mut at = l.split(':');
            let (path, line, column) = (at.next()?, at.next()?.parse::<usize>().ok()?, at.next()?.parse::<usize>().ok()?);
            let path = if path.starts_with("rust/") { path.to_owned() } else { format!("rust/{path}") };
            let text = l.contains("error[E0061]").then(|| read(&path)).flatten()?;
            let call: String = text.lines().nth(line.checked_sub(1)?)?.chars().skip(column.checked_sub(1)?).take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':')).collect();
            call.rsplit("::").next().filter(|n| !n.is_empty()).map(|n| format!("fn {n}"))
        });
        names.extend(named.filter(|n| !names.contains(n)));
    }
    let mut out = String::new();
    for name in names.into_iter().take(3) {
        let hits = find(&format!("{name}\\b"));
        let mut at = hits.lines().next().unwrap_or_default().splitn(4, ':').skip(1);
        let (Some(path), Some(line)) = (at.next(), at.next().and_then(|n| n.parse::<usize>().ok())) else { continue };
        if let Some(text) = read(path) {
            out.push_str(&format!("--- {name}, {path} at the tip ---\n{}\n", window(&text, Some(line + 8), 9)));
        }
    }
    out
}

/// The names a red's message holds that a search finds again: words of small letters with a _ in them.
fn names_in(said: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in said.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if w.len() > 5 && w.trim_matches('_').contains('_') && w.starts_with(|c: char| c.is_ascii_lowercase()) && !w.contains(|c: char| c.is_ascii_uppercase()) && !out.iter().any(|o| o == w) {
            out.push(w.to_owned());
        }
    }
    out.truncate(12);
    out
}

/// [`window`] narrowed until it fits in `most` characters, so the named line stays in it.
pub(crate) fn window_in(text: &str, line: Option<usize>, mut around: usize, most: usize) -> String {
    loop {
        let w = window(text, line, around);
        if w.len() <= most || around < 3 {
            return cap(&w, most);
        }
        around -= 2;
    }
}

/// The window of one file at the tip around a line (the first lines when none is named), numbered as the file is.
pub(crate) fn window(text: &str, line: Option<usize>, around: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let at = line.unwrap_or(1).max(1) - 1;
    let from = at.saturating_sub(around);
    let to = at.saturating_add(around).saturating_add(1).min(lines.len());
    (from..to).map(|k| format!("{}: {}", k + 1, lines[k])).collect::<Vec<_>>().join("\n")
}

/// What the context was built from, kept on the record so a reader sees what the model read.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub prompt: String,
    pub merge_base: String,
    pub files: Vec<String>,
    /// Every file the lane changed.
    pub changed: Vec<String>,
    /// The same, the likeliest cause of the red first.
    pub near: Vec<String>,
    /// The places the reds name, as looks.
    pub places: Vec<String>,
    /// The compiler named many places ([`MANY_ERRORS`]).
    pub many: bool,
    /// The names the red's message holds ([`names_in`]).
    pub names: Vec<String>,
    pub log_read: bool,
}

/// The cure's system words: the two forms an answer may take and what no answer may do.
pub const SYSTEM: &str = "You cure one red land attempt in a git repository. Decide the smallest change to the lane's tip \
that makes the named reds pass for the right reason. Answer in exactly one of three forms. \
1) A unified diff against the tip in one fenced block that starts with three backticks and the word diff, with a/ and b/ \
paths and hunk headers git apply accepts, then one line saying why. \
2) A look at the repository at the tip: one line need_files: [\"path\", \"path:120-260\", \"grep:words@folder\"] with at most \
four looks (a file, a range of its lines, or the lines git grep finds for a basic regular expression), and you are asked again with what they show. \
Look as often as the cure needs: never answer NO because something was not shown, look at it. Copy the diff's context lines \
from what was shown, without the line numbers. \
3) A line starting NO: and the reason, when the cure is not a change to the lane (an infrastructure fault, a timing or \
load flake, a red that belongs to main or that the lane's diff did not cause). \
Never weaken, skip or delete a test or an assertion, never add a lint allowance, and never edit a check, its \
allow-list or its baseline to silence it. Leave Cargo.lock out of a diff that changes a Cargo.toml: cargo writes it. A Fab job reruns the reds on the tip plus your patch, \
and only a green run is offered.";

/// The first words of the no in [SYSTEM], and what stands there for a red of main. "A red that belongs to main or
/// that the lane's diff did not cause" is a true no at a lane's own red; on main it was the end of 11 reds a day
/// whose cause the model had named.
const NO_FORM: &str = "3) A line starting NO: and the reason, when the cure is not a change to the lane (an infrastructure fault, a timing or \
load flake, a red that belongs to main or that the lane's diff did not cause). ";
const NO_ON_MAIN: &str = "3) A line starting NO: then one word for why no change of a file cures it, then the reason. The word is race (a timing or load \
flake), box (an infrastructure fault), person (somebody has to decide first: say what) or run (only a real run can write what is missing). This red is on \
main: no other lane is there to cure it, so what the change behind it forgot or broke is yours to cure, in whatever file that is. ";

/// Which words a cure was asked with: what fleet-demomc-expert judges is counted by them.
pub(crate) const WORDS: u32 = 2;
/// What a green patch gets wrong on main. The right ones added what the change had forgotten.
const FORGOT: &str = "The change behind this red was made on purpose, and it stays: never take out, narrow or put back a line of it. Look for what it forgot: \
a second list, table or place that has to know the new thing too, the client's own copy, a caller, a recorded answer, or a test whose date or text is from before the change. \
Cure every such place, not only the one the red names; look with grep: for the new name first. ";

/// The form of an answer that asks for a look: the last ask does not offer it.
const LOOK_FORM: &str = "2) A look at the repository at the tip: one line need_files: [\"path\", \"path:120-260\", \"grep:words@folder\"] with at most \
four looks (a file, a range of its lines, or the lines git grep finds for a basic regular expression), and you are asked again with what they show. \
Look as often as the cure needs: never answer NO because something was not shown, look at it. ";

/// The system words of an ask.
pub(crate) fn system(last: bool, by_edits: bool, on_main: bool) -> String {
    let form = SYSTEM.find("1) ").zip(SYSTEM.find("2) ")).map(|(a, b)| &SYSTEM[a..b]).filter(|_| by_edits).unwrap_or_default();
    let copy = "Copy the diff's context lines from what was shown, without the line numbers. ";
    let said = if form.is_empty() { SYSTEM.to_owned() } else { SYSTEM.replace(copy, "").replace(form, crate::cure_edits::FORM) };
    let said = if on_main { said.replace(NO_FORM, &format!("{NO_ON_MAIN}{FORGOT}")) } else { said };
    if last { said.replace(LOOK_FORM, "").replace("one of three forms", "one of two forms").replace("3) A line", "2) A line") } else { said }
}

/// What the changes on main say of themselves, the newest first: a landing's own line names only its lane.
fn purposes(repo: &Path, from: &str, tip: &str) -> String {
    if from.is_empty() {
        return String::new();
    }
    let said = git(repo, &["log", "--no-merges", "-n", "8", "--format=%x00%h by %an: %B", &format!("{from}..{tip}")], &[]).unwrap_or_default(); // fail-open-allow: the request says less
    let all: Vec<String> = said.split('\0').map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_owned()).collect();
    let each = PURPOSE_CHARS / all.len().max(1);
    if all.is_empty() { all.concat() } else { format!("What the change says of itself, and why it was made:\n{}\n\n", all.iter().map(|s| cap(s, each)).collect::<Vec<_>>().join("\n")) }
}

/// Build the request's prompt for one red (2 to 5 thousand tokens): the red, the failing job's failure lines, the
/// lane's diff nearest the red first, the files the red names around the named lines, and the red test's source.
pub fn build_context(red: &LandRed, repo: &Path, log: Option<&str>) -> Context {
    let mut ctx = Context::default();
    // Where the change that brought the red is known, main before it: its last green can be unknown, or many changes back.
    let before = Some(&red.guilty).filter(|g| !g.is_empty()).and_then(|g| git(repo, &["rev-parse", "--verify", &format!("{g}^1")], &[]).ok());
    let base = before.as_deref().map(str::trim).unwrap_or(if red.base.is_empty() { "origin/main" } else { &red.base });
    let mb = git(repo, &["merge-base", base, &red.tip], &[]).map(|s| s.trim().to_owned()).unwrap_or_default();
    ctx.merge_base = mb.clone();
    let changed: Vec<String> = if mb.is_empty() {
        Vec::new()
    } else {
        git(repo, &["diff", "--name-only", &mb, &red.tip], &[]).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
    };
    let at_tip = |p: &str| git(repo, &["cat-file", "-e", &format!("{}:{p}", red.tip)], &[]).is_ok();
    let found = log.map(|l| failures(l, &red.ids)).unwrap_or_default();
    // A part that does not compile is a folder; its files are named by the compiler.
    // A script's suite is named by its path.
    let ids: Vec<String> = red.ids.iter().filter(|i| !i.starts_with("types:")).take(IDS_READ).map(|i| i.split_once("::TestSuites/").map_or(i.as_str(), |(_, path)| path).to_owned()).collect();
    let said = message(&found, log);
    let mut named = named_paths(&ids, &said, &changed, &at_tip);
    ctx.names = names_in(&said);
    let sources: Vec<(&String, (String, usize))> = red.ids.iter().filter(|i| i.contains("::")).take(3).filter_map(|id| Some((id, test_place(repo, &red.tip, id)?))).collect();
    // Go names the line that failed by its file alone, which stands beside its test.
    for (_, (path, _)) in sources.iter().filter(|(_, (path, _))| path.ends_with(".go")) {
        let file = format!("{}:", path.rsplit('/').next().unwrap_or(path));
        let line = said.split(&file).nth(1).and_then(|l| l.split(':').next()?.parse::<usize>().ok());
        if line.is_some() && !named.iter().any(|(p, l)| p == path && *l == line) {
            named.push((path.clone(), line));
        }
    }
    // Beside a script's test stand the files it walks: the first line there with a name of the message is where the red is.
    if let Some((test, folder)) = red.ids.iter().find_map(|i| i.split_once("::TestSuites/")).and_then(|(_, test)| Some((test, test.rsplit_once('/')?.0))) {
        for name in &ctx.names {
            let hits = git(repo, &["grep", "-n", "-I", "-w", "-e", name, &red.tip, "--", folder], &[]).unwrap_or_default();
            for (path, line) in hits.lines().filter_map(|l| { let mut f = l.splitn(4, ':').skip(1); Some((f.next()?, f.next()?.parse::<usize>().ok()?)) }) {
                if path != test && !path.ends_with(".md") && !named.iter().any(|(p, _)| p == path) {
                    named.push((path.to_owned(), Some(line)));
                }
            }
        }
    }
    ctx.files = named.iter().map(|(p, _)| p.clone()).collect();
    ctx.changed = changed.clone();
    ctx.places = named.iter().take(WINDOWS).map(|(p, line)| line.map_or_else(|| p.clone(), |l| format!("{p}:{l}"))).collect();
    ctx.log_read = log.is_some();
    let unknown = |s: &str| if s.is_empty() { "unknown".to_owned() } else { s.to_owned() };

    let mut p = if red.lane.starts_with(crate::resident::MAIN) {
        let since = if mb.is_empty() { String::new() } else { git(repo, &["log", "--first-parent", "--format=%h %an: %s", &format!("{mb}..{}", red.tip)], &[]).unwrap_or_default() };
        format!(
            "A test is red on main itself, and it is a true red: it was asked again alone and stayed red, and {}. The lane here is main, so \"it belongs to main\" is no reason for a NO: cure it on main as it is.\n\
             The test: {}\nFirst red at {}, last green at {}. The changes between:\n{}\n",
            if crate::resident::early(red) { "no change is named for it yet: most likely one of those below brought it, one that touches what the failure names".to_owned() } else if red.guilty.is_empty() { "no single change was found guilty of it".to_owned() } else { format!("commit {} brought it: without that one the test passes", red.guilty) },
            cap(&red.ids.join(", "), IDS_CHARS), red.tip, unknown(&red.base), cap(&since, 1500),
        ) + &purposes(repo, &mb, &red.tip)
    } else { format!(
        "A change was refused, or taken out of main again, for a red. Lane {}, tip {}, author {}, main as judged {}, the lane's merge-base with it {}.\n\
         What was red: {}\n\n",
        red.lane,
        red.tip,
        unknown(&red.seat),
        unknown(&red.base),
        unknown(&mb),
        cap(&red.ids.join(", "), IDS_CHARS),
    ) };
    match log {
        Some(log) => p.push_str(&format!("The failing run {}'s failure lines:\n{}\n\n", red.job, shown(&found, log))),
        None => p.push_str(&format!("The failing run {}'s log did not read.\n\n", red.job)),
    }
    // The red test's own source: a libtest or go id names the test last (`target:file::mod::name`, `go:pkg::TestName`).
    let mut tests = String::new();
    for (id, (path, line)) in &sources {
        if let Ok(text) = git(repo, &["show", &format!("{}:{path}", red.tip)], &[]) {
            let name = id.rsplit("::").next().unwrap_or_default();
            tests.push_str(&format!("--- the red test {name}, {path} at the tip ---\n{}\n", window(&text, Some(line + 28), 32)));
        }
    }
    let tests = cap(&tests, TEST_CHARS);
    let mut windows = String::new();
    // A line the red test's source already shows needs no window of its own.
    let apart: Vec<&(String, Option<usize>)> = named
        .iter()
        .filter(|(path, line)| !line.is_some_and(|l| tests.contains(&format!(", {path} at the tip")) && tests.contains(&format!("\n{l}: "))))
        .take(WINDOWS)
        .collect();
    let share = WINDOWS_CHARS / apart.len().max(1) - 160;
    for (path, line) in &apart {
        if let Ok(text) = git(repo, &["show", &format!("{}:{path}", red.tip)], &[]) {
            // With no line named, the one that names another of these files (an include, a fixture's reader), else the top.
            let others: Vec<&str> = named.iter().filter(|(p, _)| p != path).filter_map(|(p, _)| p.rsplit('/').next()).collect();
            let line = line.or_else(|| text.lines().position(|l| others.iter().any(|o| l.contains(o))).map(|k| k + 1));
            let at = line.map(|l| format!(", around line {l}")).unwrap_or_default();
            windows.push_str(&format!("--- {path} at the tip{at} ---\n{}\n", window_in(&text, line, WINDOW_LINES, share)));
        }
    }
    let windows = cap(&windows, WINDOWS_CHARS);
    // A red of the compiler shows every place it names, not the first four files.
    let read = |p: &str| git(repo, &["show", &format!("{}:{p}", red.tip)], &[]).ok();
    let places = if red.ids.iter().any(|i| i.starts_with("types:")) { error_places(log.unwrap_or_default(), ERRORS_CHARS, &read) } else { String::new() };
    let windows = if places.is_empty() { windows } else { places + &declared(log.unwrap_or_default(), &|w| grep_at(repo, &red.tip, w, "rust/crates"), &read) };
    let least = if log.unwrap_or_default().lines().filter(|l| short_error(l)).count() >= MANY_ERRORS { ctx.many = true; ERRORS_DIFF_CHARS } else { DIFF_CHARS };
    if !mb.is_empty() {
        let stat = git(repo, &["diff", "--stat=160", &mb, &red.tip], &[]).unwrap_or_default();
        p.push_str(&format!("The lane's diff, by file:\n{}\n", cap(&stat, 1000)));
        let near = ctx.files.first().and_then(|f| f.strip_prefix("rust/crates/")).and_then(|r| r.split('/').next());
        let manifest = near.and_then(|c| git(repo, &["show", &format!("{}:rust/crates/{c}/Cargo.toml", red.tip)], &[]).ok());
        let files = nearest(&changed, &ctx.files, &manifest.unwrap_or_default());
        ctx.near = files.clone();
        let room = CONTEXT_CHARS.saturating_sub(SYSTEM.len() + p.len() + tests.len() + windows.len()).max(least);
        p.push_str(&format!("The lane's diff, nearest the red first:\n{}\n", lane_diff(repo, &mb, &red.tip, &files, room)));
    }
    if !windows.is_empty() {
        p.push_str(&format!("The files the reds name:\n{windows}\n"));
    }
    if !tests.is_empty() {
        p.push_str(&format!("The red test's source:\n{tests}\n"));
    }
    p.push_str("Answer with the diff or with NO: and the reason.");
    ctx.prompt = p;
    ctx
}

