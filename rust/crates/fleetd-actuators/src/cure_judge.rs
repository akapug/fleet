
use crate::cure_context::cap;

// ---------------------------------------------------------------------------------------------------------------------
// The answer: its form, and whether it may be offered at all.
// ---------------------------------------------------------------------------------------------------------------------

/// The two forms an answer may take, or neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Patch(String),
    /// The reason, and the files its `need_files:` line asks to read.
    No(String, Vec<String>),
    Neither(String),
}

pub(crate) const FENCE: &str = "```";

/// The looks of an answer's `need_files: ["path", "grep:words", ...]` line, none when it has none or it is no such list.
/// A grep's own brackets and backslashes stay in it, a backslash JSON does not know read as itself.
fn need_files(text: &str) -> Vec<String> {
    // A look may come as a fence named need_files or with no brackets: one look a line, or parted by commas.
    if let Some(rest) = text.split_once(&format!("{FENCE}need_files")).map(|(_, r)| r.trim_start_matches(':').trim_start()).filter(|r| !r.starts_with('[')) {
        let body = rest.split(FENCE).next().unwrap_or_default();
        return body.lines().flat_map(|l| l.split(", ")).map(|l| l.trim().trim_matches(['"', ',', '`'])).filter(|l| !l.is_empty()).map(str::to_owned).collect();
    }
    let Some(list) = text.split_once("need_files").map(|(_, rest)| rest.trim_start_matches(':').trim_start()).filter(|r| r.starts_with('[')) else {
        let words = text.lines().find_map(|l| l.trim_start().strip_prefix("need_files:")).unwrap_or_default();
        return words.split_whitespace().map(|w| w.trim_matches(['"', ',', '`', '(', ')', ';', '.'])).filter(|w| w.contains('/') && w.contains('.')).map(str::to_owned).collect();
    };
    let read = |list: &str| serde_json::Deserializer::from_str(list).into_iter::<Vec<String>>().next()?.ok();
    // fail-open-allow: a list that does not read asks for nothing, so the no stands as it was said.
    read(list).or_else(|| read(&list.replace('\\', "\\\\").replace("\\\\\"", "\\\""))).unwrap_or_default()
}

/// A diff's lines with the `diff --git` line put in where a file begins without one: git, asked to count a hunk's lines
/// itself, reads the next file's `--- a/PATH` as a removed line of the hunk before it.
pub(crate) fn with_heads(patch: &str) -> String {
    let lines: Vec<&str> = patch.lines().collect();
    let mut out = String::new();
    let mut headed = false;
    for (k, line) in lines.iter().enumerate() {
        headed = line.starts_with("diff --git ") || headed && !line.starts_with("@@ ");
        if !headed {
            let next = lines.get(k + 1).copied().unwrap_or_default();
            let pair = match (line.strip_prefix("--- a/"), *line == "--- /dev/null", next.strip_prefix("+++ b/"), next == "+++ /dev/null") {
                (Some(old), _, Some(new), _) => Some((old.trim_end(), new.trim_end())),
                (_, true, Some(new), _) => Some((new.trim_end(), new.trim_end())),
                (Some(old), _, _, true) => Some((old.trim_end(), old.trim_end())),
                _ => None,
            };
            if let Some((old, new)) = pair {
                out.push_str(&format!("diff --git a/{old} b/{new}\n"));
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Read the model's answer: a fenced diff (or a bare one) is a patch, a line starting `NO:` is a no, else neither.
pub fn parse_answer(text: &str) -> Answer {
    match read_answer(text) {
        Answer::Patch(patch) => Answer::Patch(with_heads(&patch)),
        other => other,
    }
}

fn until_prose(text: &str) -> String {
    let heads = ["diff --git ", "index ", "new file mode ", "deleted file mode ", "old mode ", "new mode ", "similarity index ", "rename "];
    let patch: Vec<&str> = text.lines().take_while(|l| l.is_empty() || l.starts_with([' ', '+', '-', '@', '\\']) || heads.iter().any(|h| l.starts_with(h))).collect();
    patch.join("\n").trim_end_matches('\n').to_owned() + "\n"
}

fn read_answer(text: &str) -> Answer {
    for word in ["diff", "patch"] {
        let fence = format!("{FENCE}{word}");
        let mut from = 0;
        while let Some(rel) = text[from..].find(&fence) {
            let after = from + rel + fence.len();
            let Some((_, body)) = text[after..].split_once('\n') else { break };
            let closed = body.find(&format!("\n{FENCE}")).map(|e| e + 1);
            let end = closed.unwrap_or(body.len());
            let patch = if closed.is_some() { body[..end].to_owned() } else { until_prose(body) };
            if patch.contains("@@") {
                return Answer::Patch(patch);
            }
            from = text.len() - body.len() + end;
        }
    }
    // No fence, or not even git's own first line.
    let starts = |word: &str| text.match_indices(word).map(|(a, _)| a).find(|a| *a == 0 || text[..*a].ends_with('\n'));
    if let Some(at) = starts("diff --git ").or_else(|| starts("--- a/").filter(|a| text[*a..].contains("\n+++ b/"))) {
        let patch = until_prose(&text[at..]);
        if patch.contains("@@") {
            return Answer::Patch(patch);
        }
    }
    if let Some(at) = text.lines().position(|l| l.trim_start().starts_with("NO:")) {
        let rest = text.lines().skip(at).collect::<Vec<_>>().join("\n");
        let said = rest.split("need_files:").next().unwrap_or_default();
        let why: String = said.trim().trim_start_matches("NO:").trim().chars().take(800).collect();
        return Answer::No(why, need_files(&rest));
    }
    let need = need_files(text);
    if !need.is_empty() {
        return Answer::No("it asks for files it was not shown".into(), need);
    }
    Answer::Neither(text.chars().take(300).collect())
}

/// What the model said beside its diff, told with a no: a right cause saves its author the search though the patch failed.
pub(crate) fn prose(text: &str) -> String {
    let text = &crate::cure_edits::beside(text);
    let of_diff = |l: &&str| l.starts_with([' ', '+', '-', '@', '\\']) || ["diff", "index "].iter().any(|h| l.starts_with(h));
    let bare = text.contains("\n@@ ");
    let said: String = text.split(FENCE).step_by(2).flat_map(str::lines).filter(|l| !(bare && of_diff(l))).collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    if said.is_empty() { String::new() } else { format!("The model's word on the cause: {}", cap(&said, 700)) }
}

pub(crate) fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("tests/")
        || path.contains("/tests/")
        || path.contains("/testdata/")
        || path.contains("/fixtures/")
        || path.starts_with("blackbox/")
        || name.ends_with("_test.go")
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || (name.starts_with("test_") && name.ends_with(".py"))
        || name.ends_with("-test")
}

/// Removed lines that carry an assertion or a test's own attribute: a patch dropping one weakens a test.
const ASSERTION_WORDS: [&str; 9] = ["assert", "#[test]", "#[tokio::test", "should_panic", "expect_err", "t.Fatal", "t.Error", "t.Fail", "panic!("];
/// Removed whitespace-collapsed Rust test attributes (catches `#[ test ]`, `#[ cfg(test) ]`, `#[ tokio::test(...) ]`).
const ASSERTION_ATTRS: [&str; 4] = ["#[test]", "#[test(", "#[tokio::test", "#[cfg(test)]"];
/// Added lines that skip a test or silence a check or a lint.
const SKIP_WORDS: [&str; 12] = [
    "#[ignore", "t.Skip", ".Skip(", "pytest.mark.skip", "unittest.skip", "@skip", "#[cfg(any())]", "#[cfg(FALSE)]",
    "#[allow(", "#![allow(", "-allow:", "nolint",
];
/// Added whitespace-collapsed lowercase Rust skip/lint attributes (catches `#[ ignore ]`, `#[cfg(false)]`, `#[expect(...)]`).
const SKIP_ATTRS: [&str; 8] = [
    "#[ignore", "#[allow(", "#![allow(", "#[expect(", "#![expect(", "#[cfg(any())]", "#[cfg(false)]", "#[cfg(not(test))]",
];

/// Why a patch weakens a test, or None. The check is code, not the model's word: a patch that removes an assertion or a
/// test attribute, adds a skip, an ignore or a lint/check allowance, deletes or renames a test file, writes a symlink,
/// gitlink or binary diff, or edits/renames a check (`checks/`: its code, allow-lists and baselines) is refused before any
/// job runs, however green it might go.
pub fn weakens_a_test(patch: &str) -> Option<String> {
    let check_file = |p: &str| {
        p.starts_with("checks/").then(|| {
            format!("the patch edits {p}, a check (its code, allow-list or baseline): a cure never changes the check that judged it")
        })
    };
    let mut path = String::new();
    let mut deleting = false;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (a, b) = rest.rsplit_once(" b/").unwrap_or(("", rest));
            let a = a.strip_prefix("a/").unwrap_or(a);
            if let Some(why) = check_file(a) {
                return Some(why);
            }
            path = b.to_owned();
            deleting = false;
            if let Some(why) = check_file(&path) {
                return Some(why);
            }
            continue;
        }
        if let Some(old) = line.strip_prefix("rename from ") {
            let old = old.trim();
            if let Some(why) = check_file(old) {
                return Some(why);
            }
            if is_test_path(old) {
                return Some(format!("the patch renames the test file {old}"));
            }
            continue;
        }
        if line.starts_with("deleted file mode") {
            deleting = true;
            continue;
        }
        if let Some(mode) = line.strip_prefix("new file mode ").or_else(|| line.strip_prefix("new mode ")) {
            let mode = mode.trim();
            if mode == "120000" || mode == "160000" {
                return Some(format!("the patch writes non-regular mode {mode} in {path}: a cure only edits regular files"));
            }
            continue;
        }
        if line == "GIT binary patch" || (line.starts_with("Binary files ") && line.ends_with(" differ")) {
            return Some(format!("the patch carries a binary diff in {path}: a cure only makes readable text changes"));
        }
        if let Some(p) = line.strip_prefix("+++ ") {
            match p.trim() {
                "/dev/null" => deleting = true,
                b => {
                    deleting = false;
                    path = b.strip_prefix("b/").unwrap_or(b).to_owned();
                }
            }
            if let Some(why) = check_file(&path) {
                return Some(why);
            }
            if deleting && is_test_path(&path) {
                return Some(format!("the patch deletes the test file {path}"));
            }
            continue;
        }
        if let Some(p) = line.strip_prefix("--- ") {
            let p = p.trim();
            if p != "/dev/null" {
                path = p.strip_prefix("a/").unwrap_or(p).to_owned();
                if let Some(why) = check_file(&path) {
                    return Some(why);
                }
            }
            continue;
        }
        if let Some(removed) = line.strip_prefix('-') {
            let compact: String = removed.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            // A Go program's own error carries the letters of a test's: "fmt.Errorf(".
            let words = removed.replace("fmt.Errorf(", "");
            if let Some(w) = ASSERTION_WORDS.iter().find(|w| words.contains(*w)).or_else(|| ASSERTION_ATTRS.iter().find(|w| compact.contains(*w))) {
                return Some(format!("the patch removes a line carrying {w:?} in {path}: {}", removed.trim()));
            }
        }
        if let Some(added) = line.strip_prefix('+') {
            let compact: String = added.chars().filter(|c| !c.is_ascii_whitespace()).map(|c| c.to_ascii_lowercase()).collect();
            if let Some(w) = SKIP_WORDS.iter().find(|w| added.contains(*w)).or_else(|| SKIP_ATTRS.iter().find(|w| compact.contains(*w))) {
                return Some(format!("the patch adds {w:?} in {path}, which skips a test or silences a check: {}", added.trim()));
            }
            let spaced = added.split_whitespace().collect::<Vec<_>>().join(" ");
            if spaced.contains("if false {") || spaced.contains("if False:") {
                return Some(format!("the patch adds a disabled branch in {path}: {}", added.trim()));
            }
        }
    }
    if deleting && is_test_path(&path) {
        return Some(format!("the patch deletes the test file {path}"));
    }
    None
}

/// Why another family reads this patch BEFORE it lands, or None: it changes the program only, and is read after. What a patch
/// does to a test, a limit, a setting or any file that is no program source could hide its own failure from the proof. In doubt
/// it is read first. `at_tip` is a file's text before the patch.
pub fn read_first(patch: &str, at_tip: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let number = |l: &str| l.bytes().any(|c| c.is_ascii_digit());
    let bare = |l: &str| l.chars().filter(|c| !c.is_ascii_digit() && *c != '_' && !c.is_whitespace()).collect::<String>();
    let bounds = |l: &str| ["const ", "static "].iter().any(|w| l.contains(w))
        || ["limit", "max", "min", "budget", "timeout", "deadline", "cap", "ceiling"].iter().any(|w| l.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).any(|x| x == *w));
    let mut files = 0;
    for file in patch.split("diff --git ").skip(1) {
        files += 1;
        let path = file.lines().next().and_then(|l| l.rsplit_once(" b/")).map_or("", |(_, b)| b.trim());
        let stem = path.rsplit('/').next().unwrap_or(path).split('.').next().unwrap_or_default();
        let source = (path.starts_with("rust/crates/") && path.contains("/src/") && path.ends_with(".rs")) || (path.starts_with("go/") && path.ends_with(".go"));
        if !source || is_test_path(path) || stem.ends_with("tests") || stem.ends_with("test") {
            return Some(format!("it changes {path}, which is not program source alone"));
        }
        // In Rust a file's tests stand behind its first test attribute.
        let is_test = |l: &str| l.contains("#[test") || l.contains("::test]") || l.contains("cfg(test") || l.contains("cfg(all(test");
        let tests_from = at_tip(path).and_then(|t| t.lines().position(is_test)).map_or(usize::MAX, |i| i + 1);
        let (mut at, mut out, mut into) = (0, Vec::new(), Vec::new());
        for line in file.lines().skip_while(|l| !l.starts_with("@@")) {
            if let Some(hunk) = line.strip_prefix("@@ -") {
                at = hunk.split([',', ' ']).next().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
                continue;
            }
            let changed = line.strip_prefix(['+', '-']);
            if let Some(l) = changed {
                if at >= tests_from || is_test(l) {
                    return Some(format!("it changes a test in {path}"));
                }
                if number(l) && bounds(l) {
                    return Some(format!("it changes a limit in {path}: {}", l.trim()));
                }
                if line.starts_with('+') { into.push(l) } else { out.push(l) }
            }
            if !line.starts_with('+') {
                at = at.saturating_add(1);
            }
        }
        if let Some(l) = out.iter().find(|l| number(l) && into.iter().any(|i| i != *l && bare(i) == bare(l))) {
            return Some(format!("it changes a number in {path}: {}", l.trim()));
        }
    }
    (files == 0).then(|| "its files did not read".to_owned())
}

/// What a told patch says of its reading: the family that wrote it never is the one that reads it.
pub(crate) fn reading(first: Option<&str>) -> String {
    match first {
        Some(why) => format!("\nREAD FIRST: land it with `fleet land enter --read-first`, so a seat of another family than Qwen reads it before it lands, because {why}."),
        None => "\nIt changes the program only: land it first; a seat of another family than Qwen reads it within the hour.".to_owned(),
    }
}

/// The hunks of a diff: the file, and the first line and the number of lines on its old side.
fn hunks(patch: &str) -> Vec<(&str, usize, usize)> {
    crate::cure_diff::parse_hunks(patch)
        .into_iter()
        // A hunk with no numbers names no line.
        .filter(|h| h.old_len > 0 || h.new_len > 0)
        .map(|h| (h.old_path, h.old_from, h.old_len))
        .collect()
}

/// How far from its own line numbers a loosely matched change may stand.
const STRAY_LINES: usize = 30;

/// Whether every hunk of a diff takes a line away, which its place is then known by.
pub(crate) fn all_remove(patch: &str) -> bool {
    let lines: Vec<&str> = patch.lines().collect();
    let (mut count, mut in_hunk, mut saw) = (0usize, false, false);
    for (k, line) in lines.iter().enumerate() {
        let header = line.starts_with("diff --git ") || (line.starts_with("--- ") && lines.get(k + 1).is_some_and(|n| n.starts_with("+++ ")));
        if header {
            if in_hunk && !saw {
                return false;
            }
            in_hunk = false;
        } else if line.starts_with("@@ ") {
            if in_hunk && !saw {
                return false;
            }
            count += 1;
            in_hunk = true;
            saw = false;
        } else if in_hunk && line.starts_with('-') {
            saw = true;
        }
    }
    count > 0 && (!in_hunk || saw)
}

/// The first change git's loose match put far from where the answer said, as file and line.
pub(crate) fn strays(asked: &str, out: &str) -> Option<(String, usize)> {
    let asked = hunks(asked);
    hunks(out)
        .into_iter()
        .find(|(path, at, _)| {
            !asked.iter().any(|(p, from, many)| {
                p == path && at.saturating_add(STRAY_LINES) >= *from && *at <= from.saturating_add(*many).saturating_add(STRAY_LINES)
            })
        })
        .map(|(path, at, _)| (path.to_owned(), at))
}

