//! A change as old lines and new lines, which this program puts into the file and git makes the diff of.

/// The first form of an answer in fire_cure::SYSTEM, said as edits.
pub(crate) const FORM: &str = "1) The change as edits, each in this form, then one line saying why:\n\
FILE: path/from/the/root\n<<<<<<< OLD\nthe lines as they are in the file now, whole lines copied from what was shown, without the line numbers\n\
=======\nthe lines that stand there instead\n>>>>>>> NEW\n\
OLD must stand in the file in exactly one place: take as many lines as that needs and no more. A line you add goes in with a line beside it \
in both parts. More edits follow one another, each with its FILE: line. ";

/// What the second ask ends on, under the true lines.
pub(crate) const ASK: &str = "Answer now with edits, not a diff: a FILE: line, then OLD with whole lines copied from these, then NEW.";

/// The most of the true lines one ask shows.
const TRUE_CHARS: usize = 14_000;

struct Edit<'a> {
    path: &'a str,
    old: Vec<&'a str>,
    new: Vec<&'a str>,
}

fn opens(line: &str) -> bool {
    line.starts_with("<<<<<<<")
}

/// The answer with its edits out: the word on the cause.
pub(crate) fn beside(text: &str) -> String {
    let mut inside = false;
    let kept = text.lines().filter(|l| {
        let was = inside;
        inside = (inside || opens(l)) && !l.starts_with(">>>>>>>");
        !(was || inside || l.trim_start().starts_with("FILE:"))
    });
    kept.collect::<Vec<_>>().join("\n")
}

/// None: the answer holds no edit. Err: one of them is not whole.
fn edits_in(text: &str) -> Option<Result<Vec<Edit<'_>>, String>> {
    let mut lines = text.lines();
    let (mut path, mut out) = ("", Vec::new());
    while let Some(line) = lines.next() {
        if let Some(named) = line.trim_start().trim_start_matches('*').strip_prefix("FILE:") {
            path = named.trim().trim_matches(['`', '*', ' ']);
        } else if opens(line) {
            let mut part = |end: &str| {
                let mut got = Vec::new();
                loop {
                    match lines.next() {
                        Some(l) if l.starts_with(end) => return Some(got),
                        Some(l) => got.push(l),
                        None => return None,
                    }
                }
            };
            let Some((old, new)) = part("=======").and_then(|old| Some((old, part(">>>>>>>")?))) else { return Some(Err("its last edit has no end".into())) };
            out.push(Edit { path, old, new });
        }
    }
    (!out.is_empty()).then_some(Ok(out))
}

/// Each file as it is with the answer's edits in. None: the answer holds none.
pub(crate) fn made(text: &str, read: &dyn Fn(&str) -> Option<String>) -> Option<Result<Vec<(String, String)>, String>> {
    let put_all = |edits: Vec<Edit<'_>>| {
        let mut files: Vec<(String, String)> = Vec::new();
        for edit in edits {
            let had = files.iter().find(|(p, _)| p == edit.path).map(|(_, t)| t.clone());
            let text = had.or_else(|| read(edit.path)).ok_or_else(|| format!("there is no file {:?} at the tip", edit.path))?;
            let text = put(&text, &edit).map_err(|why| format!("the OLD lines of an edit of {} {why}", edit.path))?;
            // A patch we keep as a file: its hunks count their own lines.
            let text = if edit.path.ends_with(".patch") { recounted(&text) } else { text };
            match files.iter_mut().find(|(p, _)| p == edit.path) { Some((_, had)) => *had = text, None => files.push((edit.path.to_owned(), text)) }
        }
        Ok(files)
    };
    Some(edits_in(text)?.and_then(put_all))
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// The text with the edit in: its old lines letter for letter, else but for the space around them, and in one place only.
fn put(text: &str, edit: &Edit<'_>) -> Result<String, String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let old = &edit.old;
    let Some(first) = old.iter().position(|l| !l.trim().is_empty()) else { return Err("are empty".into()) };
    let places = |same: fn(&str, &str) -> bool| -> Vec<usize> {
        (0..(lines.len() + 1).saturating_sub(old.len())).filter(|&n| old.iter().zip(&lines[n..]).all(|(o, l)| same(o, l))).collect()
    };
    let mut at = places(|a, b| a == b);
    let exact = !at.is_empty();
    if !exact {
        at = places(|a, b| a.trim() == b.trim());
    }
    let [at] = at[..] else { return Err(if at.is_empty() { "do not stand there".into() } else { format!("stand in {} places", at.len()) }) };
    let there = &lines[at..at + old.len()];
    let new = edit.new.iter().map(|l| {
        if exact || l.trim().is_empty() {
            return (*l).to_owned();
        }
        // The file's own line where he keeps it, and its indent for what he puts beside.
        if let Some(k) = old.iter().position(|o| o.trim() == l.trim()) {
            return there[k].to_owned();
        }
        l.strip_prefix(indent(old[first])).map_or_else(|| (*l).to_owned(), |rest| format!("{}{rest}", indent(there[first])))
    });
    let head = lines[..at].iter().map(|l| (*l).to_owned());
    let tail = lines[at + old.len()..].iter().map(|l| (*l).to_owned());
    Ok(head.chain(new).chain(tail).collect::<Vec<_>>().join("\n"))
}

/// A patch file with each hunk's count of lines as its lines are now.
fn recounted(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for (k, line) in lines.iter().enumerate() {
        let head = line.strip_prefix("@@ -").and_then(|r| r.split_once(" +")).and_then(|(old, r)| Some((old, r.split_once(" @@")?)));
        let Some((old, (new, rest))) = head else {
            out.push((*line).to_owned());
            continue;
        };
        let body = lines[k + 1..].iter().take_while(|l| l.starts_with([' ', '+', '-', '\\']) && !l.starts_with("--- a/") && !l.starts_with("--- /dev/null"));
        let (mut gone, mut come) = (0, 0);
        for l in body {
            gone += usize::from(l.starts_with([' ', '-']));
            come += usize::from(l.starts_with([' ', '+']));
        }
        let from = |s: &str| s.split(',').next().unwrap_or_default().to_owned();
        out.push(format!("@@ -{},{gone} +{},{come} @@{rest}", from(old), from(new)));
    }
    out.join("\n")
}

/// One hunk of a diff: its file (empty where none is named), the line it says it begins at, its lines.
pub(crate) struct Hunk<'a> {
    pub path: &'a str,
    pub at: usize,
    pub lines: Vec<&'a str>,
}

/// The hunks of a diff that has git's own first line before each file (fire_cure::with_heads).
pub(crate) fn hunks(patch: &str) -> Vec<Hunk<'_>> {
    let mut out: Vec<Hunk<'_>> = Vec::new();
    let (mut path, mut inside) = ("", false);
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            (path, inside) = ("", false);
        } else if let Some(head) = line.strip_prefix("@@ ") {
            inside = true;
            let at = head.trim_start_matches('-').split([',', ' ']).next().and_then(|n| n.parse().ok()).unwrap_or(1);
            out.push(Hunk { path, at, lines: Vec::new() });
        } else if let Some(hunk) = out.last_mut().filter(|_| inside) {
            hunk.lines.push(line);
        } else if let Some(to) = line.strip_prefix("+++ b/") {
            path = to.trim_end();
        }
    }
    out
}

/// The file's own lines where each hunk of a refused diff seems to mean, numbered: where most of its old lines stand close together,
/// nearest to the line it names.
pub(crate) fn true_lines(patch: &str, read: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut shown: Vec<(&str, usize, usize)> = Vec::new();
    for hunk in hunks(patch).iter().filter(|h| !h.path.is_empty()) {
        let Some(text) = read(hunk.path) else {
            out.push_str(&format!("{}: there is no such file at the tip\n", hunk.path));
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let old: Vec<&str> = hunk.lines.iter().filter(|l| l.starts_with([' ', '-'])).map(|l| l[1..].trim()).collect();
        let hit = |n: usize| usize::from(lines[n].trim().len() > 2 && old.contains(&lines[n].trim()));
        let wide = old.len() + 4;
        let mut sum: usize = (0..wide.min(lines.len())).map(hit).sum();
        let mut best = (0, usize::MAX, 0);
        for n in 0..lines.len() {
            if n > 0 {
                sum = sum + if n + wide - 1 < lines.len() { hit(n + wide - 1) } else { 0 } - hit(n - 1);
            }
            let far = (n + 1).abs_diff(hunk.at);
            if (sum, std::cmp::Reverse(far)) > (best.0, std::cmp::Reverse(best.1)) {
                best = (sum, far, n);
            }
        }
        let (from, to) = (best.2.saturating_sub(6), (best.2 + wide + 8).min(lines.len()));
        if shown.iter().any(|(p, a, b)| *p == hunk.path && *a <= from && to <= *b) {
            continue;
        }
        shown.push((hunk.path, from, to));
        out.push_str(&format!("{} (lines {} to {to} of {})\n", hunk.path, from + 1, lines.len()));
        for (n, line) in lines.iter().enumerate().take(to).skip(from) {
            if out.len() + line.len() > TRUE_CHARS {
                return out;
            }
            out.push_str(&format!("{}: {line}\n", n + 1));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// danger: lost-data: a change put at the second of two places that look alike is written where nobody meant it
    #[test]
    fn an_edit_goes_in_at_its_one_place_or_nowhere() {
        let file = "a() {\n    go(1);\n}\nb() {\n    go(1);\n}\n";
        let read = |path: &str| (path == "x.rs" || path == "k.patch").then(|| if path == "x.rs" { file.to_owned() } else { "--- a/f\n+++ b/f\n@@ -1,2 +1,3 @@ fn\n one\n+two\n three\n".to_owned() });
        let edit = |path: &str, old: &str, new: &str| super::made(&format!("**FILE:** `{path}`\n<<<<<<< OLD\n{old}\n=======\n{new}\n>>>>>>> NEW\nWhy."), &read).unwrap();
        assert_eq!(edit("x.rs", "    go(1);", "    go(2);").unwrap_err(), "the OLD lines of an edit of x.rs stand in 2 places");
        assert_eq!(edit("x.rs", "b() {\ngo(1);", "b() {\ngo(1);\ngo(2);").unwrap()[0].1, file.replace("b() {\n    go(1);", "b() {\n    go(1);\ngo(2);"));
        assert_eq!(edit("k.patch", "+two", "+two\n+more").unwrap()[0].1, "--- a/f\n+++ b/f\n@@ -1,2 +1,4 @@ fn\n one\n+two\n+more\n three\n");
        assert!(edit("y.rs", "a", "b").unwrap_err().contains("no file") && super::made("no edit", &read).is_none());
    }
}
