//! [Class::Types]: a change refused because it does not compile. The compiler is a judge no patch can talk round.
//! [Class::Row]: a list of a test names a function whose lines the change moved into another one of the same file.
//! [Class::Program]: a small change of the program alone, for a test that reads no source.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    Types,
    Row,
    Program,
}

impl Class {
    pub const ALL: [Self; 3] = [Self::Types, Self::Row, Self::Program];

    /// Its word in the setting fire.land_classes.
    pub fn word(self) -> &'static str {
        match self {
            Self::Types => "t",
            Self::Row => "b",
            Self::Program => "a",
        }
    }

    /// How often it has been opened: t is the first time, t2 after it closed once. None: this word is another class's.
    pub fn opened(self, word: &str) -> Option<usize> {
        match word.trim().strip_prefix(self.word())? {
            "" => Some(1),
            n => n.parse().ok().filter(|n| *n > 1),
        }
    }
}

/// The most lines a patch adds and removes, together, and the most files.
const LINES: usize = 10;
const FILES: usize = 2;

/// What a patch is judged by. before is a file's text without the change the red is of, at the text the patch was made on.
pub struct Look<'a> {
    pub patch: &'a str,
    /// What was red: tests, or parts that do not compile.
    pub ids: &'a [String],
    /// What the red run printed.
    pub log: &'a str,
    /// The files of the change on its way in; none for a red of main.
    pub change: &'a [String],
    /// The first of these paths on the landing engine's own list of dangers, and which one it is.
    pub danger: &'a dyn Fn(&[String]) -> Option<String>,
    pub before: &'a dyn Fn(&str) -> Option<String>,
    pub at: &'a dyn Fn(&str) -> Option<String>,
}

/// One changed place of a file: the first line it takes away on the old side, what goes and what comes.
#[derive(Debug, Default, PartialEq, Eq)]
struct Place<'a> {
    path: &'a str,
    line: usize,
    out: Vec<&'a str>,
    into: Vec<&'a str>,
}

fn places(patch: &str) -> Vec<Place<'_>> {
    let (mut all, mut path, mut old, mut now): (Vec<Place<'_>>, _, _, Place<'_>) = (Vec::new(), "", 0, Place::default());
    let (mut left_old, mut left_new) = (0usize, 0usize);
    for line in patch.lines() {
        // Inside a hunk a line is what its first sign says, whatever stands behind it.
        if left_old > 0 || left_new > 0 {
            match line.as_bytes().first() {
                Some(b'-') => {
                    if !now.into.is_empty() {
                        all.push(std::mem::take(&mut now));
                    }
                    if now.out.is_empty() {
                        now = Place { path, line: old, ..Place::default() };
                    }
                    now.out.push(&line[1..]);
                    (old, left_old) = (old + 1, left_old.saturating_sub(1));
                }
                Some(b'+') => {
                    if now.out.is_empty() && now.into.is_empty() {
                        now = Place { path, line: old, ..Place::default() };
                    }
                    now.into.push(&line[1..]);
                    left_new = left_new.saturating_sub(1);
                }
                Some(b'\\') => {}
                _ => {
                    if !(now.out.is_empty() && now.into.is_empty()) {
                        all.push(std::mem::take(&mut now));
                    }
                    (old, left_old, left_new) = (old + 1, left_old.saturating_sub(1), left_new.saturating_sub(1));
                }
            }
            continue;
        }
        if !(now.out.is_empty() && now.into.is_empty()) {
            all.push(std::mem::take(&mut now));
        }
        if let Some(both) = line.strip_prefix("diff --git a/") {
            path = both.split_once(" b/").map_or("", |(_, b)| b);
        } else if let Some(at) = line.strip_prefix("@@ -") {
            let mut sides = at.split(' ').map(|side| {
                let (from, many) = side.trim_start_matches('+').split_once(',').unwrap_or((side.trim_start_matches('+'), "1"));
                (from.parse::<usize>().unwrap_or(0), many.parse::<usize>().unwrap_or(0))
            });
            let (from, many) = sides.next().unwrap_or_default();
            (old, left_old, left_new) = (from, many, sides.next().unwrap_or_default().1);
        }
    }
    if !(now.out.is_empty() && now.into.is_empty()) {
        all.push(now);
    }
    all
}

/// A line without its spaces; empty where it is none of the program: blank, a comment, only signs.
fn bare(line: &str) -> String {
    let line = line.trim();
    if line.starts_with("//") || !line.chars().any(char::is_alphanumeric) {
        return String::new();
    }
    line.split_whitespace().collect()
}

fn times(text: &str, line: &str) -> usize {
    text.lines().filter(|l| bare(l) == line).count()
}

/// Files no patch goes to by itself, whatever the engine's list of dangers says: what judges a change, what holds a secret or a
/// price, who holds or closes a row, what stops an agent, and answers that were recorded.
pub fn never(path: &str) -> bool {
    let of = |part: &str| path.strip_prefix("rust/crates/").and_then(|p| p.strip_prefix(part)).is_some_and(|p| p.starts_with('/'));
    let name = path.rsplit('/').next().unwrap_or(path);
    let folder = |f: &str| path.starts_with(&format!("{f}/")) || path.contains(&format!("/{f}/"));
    ["fleetd-land", "fleetd-gates", "fleetd-release", "fleetd-actuators", "fleetd-hooks"].into_iter().any(of)
        || ["checks", "export", "ledger", "culture", "cultures", "rules", "hooks", "kept-client", "fixtures", "oracle", "settings"].into_iter().any(folder)
        || ["scripts/land", "scripts/public"].iter().any(|p| path.starts_with(p))
        || path.contains("scrub") || path.contains("secret") || path.contains("wallfront") || path.contains("wallhold") || path.contains("handstop")
        || (of("fleetd-seats") && ["stop", "wall", "rest"].iter().any(|w| name.contains(w)))
        || (name.starts_with("shipped_") && name.ends_with(".json"))
        || matches!(name, "Cargo.toml" | "Cargo.lock" | "routes.json" | "public_docs.rs" | "helperdoor_ends.rs" | "panetyped_doors.rs" | "lane_census.rs" | "helperplaces.rs" | "close.rs" | "selfclose.rs")
}

/// Whether the patch may go in as one of this class; Err is why it is told instead.
pub fn may(class: Class, look: &Look<'_>) -> Result<(), String> {
    let all = places(look.patch);
    puts_back(&all, look)?;
    small(&all)?;
    let paths: Vec<String> = all.iter().map(|p| p.path.to_owned()).collect::<BTreeSet<_>>().into_iter().collect();
    if let Some(path) = paths.iter().find(|p| never(p)).cloned().or_else(|| (look.danger)(&paths)) {
        return Err(format!("it touches {path}, which no program lands by itself"));
    }
    if let Some(path) = (look.danger)(look.change) {
        return Err(format!("the change it cures touches {path}, a danger, and its author hands that in"));
    }
    match class {
        Class::Types => for_the_compiler(&all, look),
        Class::Row => one_row(&all, look),
        Class::Program => of_the_program(&all, look),
    }
}

fn small(all: &[Place<'_>]) -> Result<(), String> {
    let lines: usize = all.iter().map(|p| p.out.len() + p.into.len()).sum();
    let files: BTreeSet<&str> = all.iter().map(|p| p.path).collect();
    let crates: BTreeSet<&str> = files.iter().map(|p| p.strip_prefix("rust/crates/").and_then(|p| p.split('/').next()).unwrap_or(p)).collect();
    if all.is_empty() || files.contains("") {
        return Err("its lines do not read".into());
    }
    if lines > LINES || files.len() > FILES || crates.len() > 1 {
        return Err(format!("it is {lines} lines in {} files of {} parts, and at most {LINES} in {FILES} files of one part go in by themselves", files.len(), crates.len()));
    }
    Ok(())
}

fn puts_back(all: &[Place<'_>], look: &Look<'_>) -> Result<(), String> {
    for place in all {
        let Some(before) = (look.before)(place.path) else { continue };
        let at = (look.at)(place.path).unwrap_or_default(); // fail-open-allow: a file the change removed is empty now, and each line of it that comes is put back
        for line in &place.into {
            let one = bare(line);
            if !one.is_empty() && times(&before, &one) > times(&at, &one) {
                return Err(format!("it puts back a line the change took out of {}: {}", place.path, line.trim()));
            }
        }
        let whole = |text: &str| text.lines().map(bare).collect::<String>();
        let piece: String = place.into.iter().map(|l| bare(l)).collect();
        if piece.len() >= 12 && whole(&before).matches(&piece).count() > whole(&at).matches(&piece).count() {
            return Err(format!("it puts back what the change took out of {}", place.path));
        }
    }
    Ok(())
}

/// The places the compiler's own errors name, as file and line.
fn named_by_the_compiler(log: &str) -> BTreeSet<(String, usize)> {
    let place = |line: &str| {
        let (at, _) = line.trim_start().split_once(": error")?;
        let mut parts = at.split(':');
        let (file, line) = (parts.next()?, parts.next()?.parse().ok()?);
        file.ends_with(".rs").then(|| (if file.starts_with("crates/") { format!("rust/{file}") } else { file.to_owned() }, line))
    };
    log.lines().filter_map(place).collect()
}

/// A line comes in the place of each that goes, and one goes only where the compiler points at it: it says that this very line is
/// wrong, so nothing the change means is lost with it unseen.
fn for_the_compiler(all: &[Place<'_>], look: &Look<'_>) -> Result<(), String> {
    if look.ids.is_empty() || !look.ids.iter().all(|id| id.starts_with("types:")) {
        return Err("its red is no refusal of the compiler".into());
    }
    let named = named_by_the_compiler(look.log);
    if named.is_empty() {
        return Err("the compiler names no line in the red run".into());
    }
    for place in all {
        if let Some(l) = place.into.iter().find(|l| silences(l)) {
            return Err(format!("it silences the compiler or leaves a hole: {}", l.trim()));
        }
        if let Some(what) = invents(place) {
            return Err(format!("it chooses a meaning that nobody wrote: {what}"));
        }
        if place.out.is_empty() {
            let near = |(file, line): &(String, usize)| file == place.path && line.abs_diff(place.line) <= NEAR;
            if !named.iter().any(near) && !place.into.iter().all(|l| l.trim().is_empty() || l.starts_with("use ") || missed(look.log, place, l)) {
                return Err(format!("it adds to {}:{}, and the compiler names no line near it", place.path, place.line));
            }
            continue;
        }
        if place.into.iter().all(|l| bare(l).is_empty()) {
            return Err(format!("it takes {} lines out of {} and puts none in their place", place.out.len(), place.path));
        }
        if let Some((k, l)) = place.out.iter().enumerate().find(|(k, _)| !named.contains(&(place.path.to_owned(), place.line + k))) {
            return Err(format!("it changes {}:{}, which the compiler does not name: {}", place.path, place.line + k, l.trim()));
        }
    }
    Ok(())
}

/// So far below the first line of a literal its last field may stand.
const LITERAL: usize = 20;

/// Whether this line is a field the compiler misses in a literal of a test: it names the literal's first line, and
/// the field comes at its end.
fn missed(log: &str, place: &Place<'_>, line: &str) -> bool {
    let Some((name, _)) = line.trim().split_once(": ").filter(|(_, value)| value.ends_with(',')) else { return false };
    place.path.contains("/tests/") && log.lines().any(|l| {
        let of = l.split_once("missing field").map_or("", |(_, l)| l.split(" in ").next().unwrap_or(l));
        of.contains(&format!("`{name}`")) && named_by_the_compiler(l).iter().any(|(file, n)| file == place.path && (*n..=n + LITERAL).contains(&place.line))
    })
}

/// So far from a line the compiler names may a line come where none goes.
const NEAR: usize = 3;

/// What a patch says that its change did not, and that compiles in silence: an arm for all the rest or with nothing
/// behind it, a default, a panic, a function of its own. What stands in the lines it takes away is not new.
fn invents(place: &Place<'_>) -> Option<String> {
    let told = |lines: &[&str]| {
        let code = |cut: bool| -> String {
            let lines = lines.iter().filter(|l| !l.trim_start().starts_with("//")).map(|l| if cut { l.split(" //").next().unwrap_or(l) } else { l });
            lines.flat_map(str::chars).filter(|c| !c.is_whitespace()).collect()
        };
        let mut found: Vec<String> = Vec::new();
        for text in [code(true), code(false)] {
            for (at, _) in text.match_indices("=>") {
                let (arm, then) = (&text[..at], &text[at + 2..]);
                if arm.strip_suffix('_').is_some_and(|a| !a.ends_with(|c: char| c.is_alphanumeric() || c == '_')) {
                    found.push("an arm for all the rest, _ =>".into());
                }
                let ends = |rest: &str| rest.is_empty() || rest.starts_with([',', '}', ';']);
                if let Some(empty) = EMPTY.iter().find(|e| then.strip_prefix(**e).is_some_and(ends)) {
                    found.push(format!("an arm with nothing behind it, => {empty}"));
                }
            }
            // In the program the empty value of a new field is a meaning too; in a test it is the seam that is not used.
            for (at, _) in text.match_indices(':').filter(|_| !place.path.contains("/tests/")) {
                let ends = |rest: &str| rest.is_empty() || rest.starts_with([',', '}']);
                if let Some(empty) = ["\"\"", "None", "false", "0"].iter().find(|e| text[at + 1..].strip_prefix(**e).is_some_and(ends)) {
                    found.push(format!("a field with nothing in it, {empty}"));
                }
            }
            for word in ["::default()", "unwrap_or_default()", "panic!("] {
                found.extend(text.matches(word).map(str::to_owned));
            }
        }
        found.extend(lines.iter().filter_map(|l| {
            let name: String = l.split_once("fn ").filter(|(b, _)| b.split_whitespace().all(|w| w.starts_with("pub") || ["async", "const", "unsafe", "extern", "in"].contains(&w)))?.1.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            Some(format!("a function of its own, fn {name}"))
        }));
        found
    };
    let mut had = told(&place.out);
    told(&place.into).into_iter().find(|what| had.iter().position(|h| h == what).map(|k| had.swap_remove(k)).is_none())
}

const EMPTY: [&str; 15] = ["{}", "()", "true", "false", "None", "0", "\"\"", "Ok(())", "Ok(false)", "Ok(true)", "Ok(None)", "continue", "return", "Vec::new()", "String::new()"];

fn silences(line: &str) -> bool {
    let one: String = line.split_whitespace().collect();
    ["#[allow", "#![allow", "#[expect", "#[cfg", "#[ignore", "todo!(", "unimplemented!(", "unreachable!(", "unsafe{", "transmute"].iter().any(|w| one.contains(w))
}

/// "FILE::NAME" and all that stands behind it, of a row in a list.
fn row(line: &str) -> Option<(&str, &str, &str)> {
    let (named, rest) = line.trim().strip_prefix("(\"")?.split_once('"')?;
    let (file, name) = named.rsplit_once("::")?;
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (plain && file.ends_with(".rs") && rest.starts_with(", \"") && rest.ends_with("\"),")).then_some((file, name, rest))
}

/// So many signs of a body in a row are the same code.
const MOVED: usize = 24;

/// The body of a function of this name without its first line, spaces and comments.
fn body(text: &str, name: &str) -> String {
    let mut lines = text.lines().skip_while(|l| !declares(l, name));
    let Some(head) = lines.next() else { return String::new() };
    let edge = &head[..head.len() - head.trim_start().len()];
    let end = format!("{edge}}}");
    let one = head.trim_end().ends_with('}');
    lines.take_while(|l| !one && l.trim_end() != end).map(bare).collect()
}

fn declares(line: &str, name: &str) -> bool {
    line.split_once("fn ").is_some_and(|(_, l)| l.strip_prefix(name).is_some_and(|l| l.starts_with(['(', '<'])))
}

/// One row of a list in a test: its name alone changes, from a function to another one of the same file. That the old one no longer
/// matches the test's scan and the new one does, the runs say: red without the patch names the new one, and with the patch in the
/// place of the old one it is green. Here is seen that the matching lines moved there with the change, and that no other file can call
/// the new one: on the list a helper many use would be a way in for all of them. Who calls it in its own file the reader sees.
fn one_row(all: &[Place<'_>], look: &Look<'_>) -> Result<(), String> {
    let [Place { path, out, into, line }] = all else { return Err("it changes more than one place".into()) };
    let ([out], [into]) = (&out[..], &into[..]) else { return Err("it adds or removes a row".into()) };
    if !(path.contains("/tests/") && path.ends_with(".rs")) {
        return Err(format!("{path} is no file of tests"));
    }
    let (Some((file, old, why)), Some((to, new, kept))) = (row(out), row(into)) else { return Err("what it changes is no row of a list that names a function".into()) };
    if file != to || why != kept || old == new {
        return Err("it changes more of the row than the function's name".into());
    }
    let list = (look.at)(path).unwrap_or_default(); // fail-open-allow: an empty text has no such list, which is a no
    let in_list = list.lines().take(line.saturating_sub(1)).filter(|l| !l.is_empty() && !l.starts_with(char::is_whitespace) && !l.starts_with("//")).last();
    if !in_list.is_some_and(|l| (l.contains("const ") || l.contains("static ")) && l.trim_end().ends_with('[')) {
        return Err("the row is in no list".into());
    }
    let named = format!("{file}::{new}");
    if list.contains(&format!("\"{named}\"")) {
        return Err(format!("the list names {named} already"));
    }
    if !look.log.contains(&named) {
        return Err(format!("the red run does not name {named}"));
    }
    let source = format!("rust/crates/{file}");
    let (before, at) = ((look.before)(&source).unwrap_or_default(), (look.at)(&source).unwrap_or_default()); // fail-open-allow: no text has no moved line, which is a no
    let (was, is, there) = (body(&before, old), body(&at, old), body(&at, new));
    // As one text each, for a line that moves is often broken in another way there.
    let moved = |k: usize| was.get(k..k + MOVED).is_some_and(|piece| piece.contains('(') && there.contains(piece) && !is.contains(piece));
    if !(0..was.len()).any(moved) {
        return Err(format!("nothing of {old} moved into {new} with the change"));
    }
    if let Some(head) = at.lines().find(|l| declares(l, new)).filter(|l| l.trim_start().starts_with("pub")) {
        return Err(format!("{new} is open to other files, so the list would let them all in: {}", head.trim()));
    }
    Ok(())
}

/// The words and signs of a line; a string or a number is one word.
fn words(line: &str) -> Vec<&str> {
    let (mut out, mut rest) = (Vec::new(), line.trim());
    while let Some(c) = rest.chars().next() {
        let word = |c: char| c.is_alphanumeric() || c == '_';
        let n = if word(c) { rest.find(|c| !word(c)).unwrap_or(rest.len()) } else { c.len_utf8() };
        if !c.is_whitespace() {
            out.push(&rest[..n]);
        }
        rest = &rest[n..];
    }
    out
}

fn renames(all: &[Place<'_>]) -> Option<(String, String)> {
    let of = |side: fn(&Place<'_>) -> String| all.iter().map(side).collect::<Vec<_>>().join("\n");
    let (out, into) = (of(|p| p.out.join("\n")), of(|p| p.into.join("\n")));
    let (out, into) = (words(&out), words(&into));
    if out.len() != into.len() {
        return None;
    }
    let (mut new, mut declared) = (BTreeMap::new(), None);
    for (k, (a, b)) in out.iter().zip(&into).enumerate().filter(|(_, (a, b))| a != b) {
        if !a.starts_with(|c: char| c.is_alphabetic() || c == '_') || *new.entry(*a).or_insert(*b) != *b {
            return None;
        }
        if k > 0 && ["fn", "struct", "enum", "const", "static", "type", "trait", "mod", "let", "mut"].contains(&out[k - 1]) {
            declared = Some(((*a).to_owned(), (*b).to_owned()));
        }
    }
    declared
}

/// The file a test stands in, by its id, and its text.
fn test_text(id: &str, at: &dyn Fn(&str) -> Option<String>) -> Option<(String, String)> {
    let (file, name) = id.split_once(':')?.1.split_once("::")?;
    let folder = file.rsplit_once('/')?.0;
    let mods: Vec<&str> = name.split("::").collect();
    let read = |path: String| at(&path).map(|text| (path, text));
    (1..mods.len()).rev().flat_map(|n| [format!("{folder}/{}.rs", mods[..n].join("/")), format!("{folder}/{}/mod.rs", mods[..n].join("/"))]).find_map(read).or_else(|| read(file.to_owned()))
}

/// Whether a test looks at the program's text: then a patch can turn it by changing how a thing is written.
fn reads_source(id: &str, text: &str) -> bool {
    id.contains("fleetd-source-checks") || text.contains("CARGO_MANIFEST_DIR") || text.contains("read_dir(") || text.contains("/src/") || text.contains(".rs\")")
}

fn of_the_program(all: &[Place<'_>], look: &Look<'_>) -> Result<(), String> {
    if let Some(why) = crate::fire_cure::read_first(look.patch, look.at) {
        return Err(why);
    }
    if look.ids.is_empty() {
        return Err("no test is named".into());
    }
    for id in look.ids {
        let Some((path, text)) = test_text(id, look.at) else { return Err(format!("the text of its test is not found: {id}")) };
        if reads_source(id, &text) {
            return Err(format!("its test in {path} reads files, and may look at how the program is written"));
        }
    }
    if let Some((old, new)) = renames(all) {
        return Err(format!("it only gives {old} another name, {new}"));
    }
    if all.iter().all(|p| p.into.iter().all(|l| bare(l).is_empty())) {
        return Err("it only takes lines away".into());
    }
    Ok(())
}
