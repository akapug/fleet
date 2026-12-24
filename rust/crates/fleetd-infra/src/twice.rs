//! What stands in two places, found by the machine in any language: in an area as a whole, and in what an agent just wrote.
//!
//! Text is read as words and signs. The names a writer picks (variables, types, the function's own name) count only by where
//! they come back, the names it calls count as they are: a copy whose variables were renamed is still a copy. Lines that
//! start with `//` or `#` are left out.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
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
}

struct Text {
    path: String,
    /// The line of each word or sign.
    line: Vec<usize>,
    /// One number per window of words that starts there.
    windows: Vec<u64>,
}

const PRIME: u64 = 0x0100_0000_01b3;
/// What one step of the window multiplies by: odd, with bits all over.
const STEP: u64 = 0x9e37_79b9_7f4a_7c15;

fn number(bytes: &[u8]) -> u64 {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
    (h ^ (h >> 32)).wrapping_mul(STEP)
}

/// Each word or sign of a text with its line, blanks and whole-line comments left out.
fn words(text: &str) -> Vec<(&str, usize)> {
    let part = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::with_capacity(text.len() / 5);
    for (i, line) in text.lines().enumerate() {
        let mut rest = line.trim_start();
        if rest.starts_with("//") || rest.starts_with('#') {
            continue;
        }
        while let Some(c) = rest.chars().next() {
            let end = if part(c) { rest.find(|c| !part(c)).unwrap_or(rest.len()) } else { c.len_utf8() };
            out.push((&rest[..end], i + 1));
            rest = rest[end..].trim_start();
        }
    }
    out
}

fn is_word(words: &[(&str, usize)], i: usize) -> bool {
    words.get(i).is_some_and(|(w, _)| w.starts_with(|c: char| c.is_alphabetic() || c == '_'))
}

/// A name that is called: before a bracket or after a dot, and not the name being given to something ("fn name(").
fn called(words: &[(&str, usize)], i: usize) -> bool {
    let sign = |i: usize| words.get(i).map_or("", |(w, _)| w);
    is_word(words, i) && ((matches!(sign(i + 1), "(" | "!") && !(i > 0 && is_word(words, i - 1))) || (i > 0 && sign(i - 1) == "."))
}

fn read(path: &str, text: &str, window: usize) -> Text {
    let words = words(text);
    // A picked name counts by how far back it stood before; one that did not stand before within the window counts as new.
    let new = number(b"a name");
    let mut value: Vec<u64> = Vec::with_capacity(words.len());
    // Where a picked name comes back after it stood here: 0 when it does not.
    let mut next: Vec<usize> = vec![0; words.len()];
    let mut last: HashMap<&str, usize> = HashMap::new();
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
    Text { path: path.to_owned(), line: words.iter().map(|(_, l)| *l).collect(), windows }
}

/// Runs of at least `window` words of `area` that stand a second time in it or in `rest`, the most lines first. `window` is
/// at least 1. `rest` is read one file at a time.
pub fn twice(area: &[Source], rest: impl IntoIterator<Item = Source>, window: usize) -> Vec<Twice> {
    let window = window.max(1);
    let area: Vec<Text> = area.iter().map(|(p, t)| read(p, t, window)).collect();
    // The first place each window of the area stands at.
    let mut first: HashMap<u64, (usize, usize)> = HashMap::new();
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
        let text = read(&path, &text, window);
        let mut i = 0;
        while i < text.windows.len() {
            i += first.get(&text.windows[i]).map_or(1, |&(o, j)| copy(&area[o], j, &text, i, usize::MAX, window, &mut found));
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse((f.here.to - f.here.from, f.words)));
    found
}

/// Notes the run that starts at word `j` of `here` and word `i` of `there`, at most `most` words long; answers its length.
fn copy(here: &Text, j: usize, there: &Text, i: usize, most: usize, window: usize, found: &mut Vec<Twice>) -> usize {
    let same = here.windows[j..].iter().zip(&there.windows[i..]).take_while(|(a, b)| a == b).count();
    let words = (same + window - 1).min(most);
    let span = |text: &Text, at: usize| Span { path: text.path.clone(), from: text.line[at], to: text.line[at + words - 1] };
    found.push(Twice { here: span(here, j), there: span(there, i), words });
    words
}

/// How long git may take to name the changed lines or the files.
const GIT_WAIT: Duration = Duration::from_secs(10);
const SHOWN: usize = 5;
/// A shorter name stands in too many files to tell one from another.
const TELLING: usize = 7;
/// So many names of one stretch are looked for together.
const TOGETHER: usize = 4;
const USAGE: &str = "usage: fleetd twice WORDS FILE\nwhat the lines changed in FILE (against HEAD) hold that stands elsewhere in its checkout, WORDS words and signs or more";

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = crate::child::bounded(Command::new("git").arg("-C").arg(root).args(args), None, GIT_WAIT).map_err(|e| format!("git: {e}"))?;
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

/// The runs of `file` that stand elsewhere and were for the most part written now, once for each place in it.
fn written(file: &Path, words: usize) -> Result<Vec<Twice>, String> {
    let root = file.ancestors().skip(1).find(|d| d.join(".git").exists()).ok_or("the file is in no git checkout")?;
    let name = file.strip_prefix(root).ok().and_then(Path::to_str).ok_or("the file's name is no text")?;
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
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
    let mut ask = vec!["grep", "-o", "-z", "-F"];
    ask.extend(names.iter().flat_map(|n| ["-e", n]));
    let same_language = format!(":(top,glob)**/*.{end}");
    ask.extend(["--", &same_language, ":(top,exclude,attr:linguist-vendored)"]);
    let said = git(root, &ask)?;
    let is_new = |span: &Span| {
        let lines = (span.from..=span.to).filter(|l| new.iter().any(|(from, to)| (from..=to).contains(&l))).count();
        2 * lines > span.to - span.from
    };
    // A file that is no text holds no copy.
    let rest = holders(&said, &stretches).into_iter().filter(|p| *p != name).filter_map(|p| Some((p.to_owned(), std::fs::read_to_string(root.join(p)).ok()?)));
    let mut told: Vec<Twice> = Vec::new();
    for t in twice(&[(name.to_owned(), text.clone())], rest, words) {
        // Inside one file either end can be the new one.
        let t = if t.there.path == name && !is_new(&t.here) { Twice { here: t.there, there: t.here, words: t.words } } else { t };
        if is_new(&t.here) && !told.iter().any(|o| o.here.from <= t.here.to && t.here.from <= o.here.to) {
            told.push(t);
        }
    }
    Ok(told)
}

/// `fleetd twice WORDS FILE`: a note for whoever wrote it, one line per copy as `file:line: ...`; it refuses nothing.
pub fn cli(args: &[String]) -> i32 {
    let (Some(words), Some(file), 2) = (args.first().and_then(|w| w.parse().ok()), args.get(1), args.len()) else {
        eprintln!("{USAGE}");
        return 2;
    };
    match written(Path::new(file), words) {
        Ok(told) => {
            for t in told.iter().take(SHOWN) {
                println!(
                    "{file}:{}: lines {} to {} stand already at {} lines {} to {}. Next: use that one, or move it where both reach it",
                    t.here.from, t.here.from, t.here.to, t.there.path, t.there.from, t.there.to
                );
            }
            0
        }
        Err(why) => {
            eprintln!("not checked: {why}");
            2
        }
    }
}
