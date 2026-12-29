//! [Class::Types]: a change refused because it does not compile. The compiler is a judge no patch can talk round.
//! A patch for a red test never goes in by itself.

use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    Types,
    /// A patch for a red of main that a seat took with one word (cure_up.rs). fire.take_word opens it, not fire.land_classes.
    Taken,
}

impl Class {
    /// Those that go in with no hand on them.
    pub const ALL: [Self; 1] = [Self::Types];

    /// Its word in the setting fire.land_classes.
    pub fn word(self) -> &'static str {
        match self {
            Self::Types => "t",
            Self::Taken => "w",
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

/// How often a line stands in a text, whatever its spaces.
pub(crate) fn times(text: &str, line: &str) -> usize {
    let line = bare(line);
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

/// The landing door's own files and their tests: shut to every program.
pub(crate) fn door(path: &str) -> bool {
    ["rust/crates/fleetd-land/", "rust/crates/fleetd-gates/src/land/", "rust/crates/fleetd-gates/tests/land", "checks/", "scripts/land"].iter().any(|p| path.starts_with(p))
}

/// Whether the patch may go in for a change that did not compile; Err is why it is told instead.
pub fn may(look: &Look<'_>) -> Result<(), String> {
    let all = places(look.patch);
    // The compiler names the line that has to change, and for_the_compiler asks for another in its place.
    if let Some(what) = found(&all, look.before, look.at).into_iter().find(|f| !matches!(f, Against::Alters(..))) {
        return Err(what.says());
    }
    let fields = only_missing_fields(&all, look);
    if !fields {
        small(&all)?;
    }
    let paths: Vec<String> = all.iter().map(|p| p.path.to_owned()).collect::<BTreeSet<_>>().into_iter().collect();
    if let Some(path) = paths.iter().find(|p| if fields { door(p) } else { never(p) }).cloned().or_else(|| (look.danger)(&paths)) {
        return Err(format!("it touches {path}, which no program lands by itself"));
    }
    // The change was handed in with its danger by its author, and the door treats this entry as it treated his.
    if let Some(path) = look.change.iter().find(|p| door(p)) {
        return Err(format!("the change it cures touches {path}, a file of the landing door, and its author hands that in"));
    }
    if fields { Ok(()) } else { for_the_compiler(&all, look) }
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

/// What a green patch does to the change behind its red.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Against {
    Back(String, String),
    /// It takes out a line the change brought.
    Out(String, String),
    /// It puts one more condition into a line the change brought.
    Narrows(String, String),
    /// It writes a line the change brought in another way.
    Alters(String, String),
    /// It only adds a text to a list: that turns a test which reads the list, and says nothing about the text.
    Longer(String, String),
}

impl Against {
    pub(crate) fn says(&self) -> String {
        match self {
            Self::Back(path, line) => format!("it puts back a line the change took out of {path}: {line}"),
            Self::Out(path, line) => format!("it takes out a line the change brought to {path}: {line}"),
            Self::Narrows(path, line) => format!("it puts a condition more into a line the change brought to {path}: {line}"),
            Self::Alters(path, line) => format!("it writes a line the change brought to {path} in another way: {line}"),
            Self::Longer(path, line) => format!("it only makes a list in {path} longer: {line}"),
        }
    }

    /// The file and the line of the change it is about; None where it takes nothing of it.
    pub(crate) fn takes(&self) -> Option<(&str, &str)> {
        match self {
            Self::Back(path, line) | Self::Out(path, line) | Self::Narrows(path, line) | Self::Alters(path, line) => Some((path, line)),
            Self::Longer(..) => None,
        }
    }
}

type Read<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The first of what a patch does to its change, the plainest first. Of a red of the compiler a line in another way is the cure itself.
pub(crate) fn against(patch: &str, compiler: bool, before: Read<'_>, at: Read<'_>) -> Option<Against> {
    let mut all = found(&places(patch), before, at);
    all.retain(|f| !(compiler && matches!(f, Against::Alters(..))));
    all.sort();
    all.into_iter().next()
}

fn found(all: &[Place<'_>], before: Read<'_>, at: Read<'_>) -> Vec<Against> {
    let mut out = Vec::new();
    let comes: BTreeSet<String> = all.iter().flat_map(|p| &p.into).map(|l| bare(l)).collect();
    for place in all {
        let of = |line: &str| (place.path.to_owned(), line.trim().to_owned());
        // fail-open-allow: a file the change made had no line before, and one it removed has none now
        let (was, is) = (before(place.path).unwrap_or_default(), at(place.path).unwrap_or_default());
        out.extend(place.into.iter().find(|l| !bare(l).is_empty() && times(&was, l) > times(&is, l)).map(|l| of(l)).map(|(p, l)| Against::Back(p, l)));
        // As one piece too, where its lines are broken in another way.
        let whole = |text: &str| text.lines().map(bare).collect::<String>();
        let piece: String = place.into.iter().map(|l| bare(l)).collect();
        if piece.len() >= 12 && whole(&was).matches(&piece).count() > whole(&is).matches(&piece).count() {
            let (p, l) = of(place.into.iter().find(|l| !bare(l).is_empty()).unwrap_or(&""));
            out.push(Against::Back(p, l));
        }
        // A line that only moves, or whose spaces change, is not taken.
        let brought: Vec<&str> = place.out.iter().copied().filter(|l| !bare(l).is_empty() && times(&is, l) > times(&was, l) && !comes.contains(&bare(l))).collect();
        let Some(first) = brought.first().map(|l| of(l)) else { continue };
        if piece.is_empty() {
            out.push(Against::Out(first.0, first.1));
        } else if is_code(place.path) && !crate::fire_cure::is_test_path(place.path) {
            let (old, new) = (brought.join("\n"), place.into.join("\n"));
            let (old, new) = (words(&old), words(&new));
            let ands = |of: &[&str]| of.windows(2).filter(|w| *w == ["&", "&"]).count();
            let mut rest = new.iter();
            if ands(&new) > ands(&old) {
                out.push(Against::Narrows(first.0, first.1));
            } else if !old.iter().all(|w| rest.any(|n| n == w)) {
                out.push(Against::Alters(first.0, first.1));
            }
        }
    }
    out.extend(longer(all, at));
    out
}

/// Whether a line of this file is a line of a program: in a list or a guide one line is a whole text, and a word more changes it.
fn is_code(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_none_or(|(_, end)| ["rs", "go", "sh", "py", "mjs", "js", "ts"].contains(&end))
}

/// The first text a patch adds to a list, where every word it had stays and nothing but texts comes, each bare or
/// in the wrapper its neighbours stand in: json!(..), Some(..). hid that a patch only took an answer out of a
/// comparison.
fn longer(all: &[Place<'_>], at: Read<'_>) -> Option<Against> {
    // The texts, and what stands around them: what is not a text, from comma to comma, and whether a text is in it.
    let of = |lines: Vec<&str>| {
        let (mut texts, mut code) = (Vec::new(), vec![(String::new(), false)]);
        for line in lines.into_iter().filter(|l| !bare(l).is_empty()) {
            let mut inside = false;
            let mut text = String::new();
            let mut signs = line.chars();
            while let Some(c) = signs.next() {
                let (around, holds) = code.last_mut()?;
                match c {
                    '"' if inside => {
                        texts.push(std::mem::take(&mut text));
                        inside = false;
                    }
                    '"' => (inside, *holds) = (true, true),
                    '\\' if inside => text.extend(std::iter::once(c).chain(signs.next())),
                    _ if inside => text.push(c),
                    ',' => code.push((String::new(), false)),
                    _ if c.is_whitespace() || "()[]:".contains(c) => {}
                    _ => around.push(c),
                }
            }
        }
        Some((texts, code))
    };
    let ((had, was), (mut has, is)) = (of(all.iter().flat_map(|p| p.out.iter().copied()).collect())?, of(all.iter().flat_map(|p| p.into.iter().copied()).collect())?);
    for text in &had {
        has.remove(has.iter().position(|t| t == text)?);
    }
    let whole = |code: &[(String, bool)]| code.iter().map(|(around, _)| around.as_str()).collect::<String>();
    let (code, same) = (whole(&was), whole(&is));
    let more = same.len().checked_sub(code.len())?;
    let beside = |w: &str| all.iter().any(|p| {
        let text = at(p.path).unwrap_or_default(); // fail-open-allow: a file that does not read shows no neighbour
        of(text.lines().skip(p.line.saturating_sub(4)).take(p.out.len() + 6).collect()).is_some_and(|(_, near)| near.iter().any(|(around, holds)| *holds && around.ends_with(w)))
    });
    let wrapped = || is.iter().any(|(w, holds)| *holds && !w.is_empty() && !w.contains(';') && more % w.len() == 0 && same.replacen(w.as_str(), "", more / w.len()) == code && beside(w));
    let first = has.first().filter(|_| code == same || wrapped())?;
    let place = all.iter().find(|p| p.into.iter().any(|l| l.contains(first.as_str())))?;
    Some(Against::Longer(place.path.to_owned(), format!("\"{first}\"")))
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

/// The one shape that size and most of the list do not hold: the change has a new field, and the patch adds it,
/// empty, where the compiler misses it, in tests alone.
fn only_missing_fields(all: &[Place<'_>], look: &Look<'_>) -> bool {
    let errors: Vec<(String, usize, Vec<&str>)> = look.log.lines().filter_map(|l| {
        let names = l.split_once("missing field")?.1.split(" in ").next()?.split('`').skip(1).step_by(2).collect();
        named_by_the_compiler(l).into_iter().next().map(|(file, line)| (file, line, names))
    }).collect();
    let fits = |place: &Place<'_>| {
        let (old, new) = (place.out.join("\n"), place.into.join("\n"));
        let mut old = words(&old).into_iter().peekable();
        let more: Vec<&str> = words(&new).into_iter().filter(|w| old.next_if_eq(w).is_none()).collect();
        let text = (look.at)(place.path).unwrap_or_default(); // fail-open-allow: no text has no test in it, which is a no
        let misses = |field: &str| errors.iter().any(|(file, line, names)| file == place.path && (*line..=line + LITERAL).contains(&place.line) && names.contains(&field));
        old.next().is_none() && !more.is_empty() && fields_of(&more).is_some_and(|fields| fields.into_iter().all(misses)) && (place.path.contains("/tests/") || in_tests(&text, place.line))
    };
    !all.is_empty() && look.ids.iter().all(|id| id.starts_with("types:")) && all.iter().all(fits)
}

/// The names in "a: None, b: 0": each with a value that says nothing. None: something else stands there.
fn fields_of<'a>(words: &[&'a str]) -> Option<Vec<&'a str>> {
    const EMPTY: [&[&str]; 6] = [&["None"], &["false"], &["0"], &["vec", "!", "[", "]"], &["String", ":", ":", "new", "(", ")"], &["Default", ":", ":", "default", "(", ")"]];
    let (mut rest, mut names) = (words, Vec::new());
    loop {
        while let [",", more @ ..] = rest {
            rest = more;
        }
        let [name, ":", more @ ..] = rest else { return rest.is_empty().then_some(names) };
        let value = EMPTY.iter().find(|v| more.starts_with(v))?;
        rest = &more[value.len()..];
        if !matches!(rest, [] | [",", ..]) {
            return None;
        }
        names.push(*name);
    }
}

/// Whether this line stands in a module of tests: from its #[cfg(test)] to the brace that ends it, both at the edge.
fn in_tests(text: &str, line: usize) -> bool {
    let (mut marked, mut inside) = (false, false);
    for (n, l) in text.lines().enumerate() {
        if n + 1 == line {
            return inside;
        }
        if l.starts_with("#[cfg(test)]") {
            marked = true;
        } else if marked && !l.starts_with("#[") {
            inside = (l.starts_with("mod ") || l.starts_with("pub mod ") || l.starts_with("pub(crate) mod ")) && l.ends_with('{');
            marked = false;
        } else if l == "}" {
            inside = false;
        }
    }
    false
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
