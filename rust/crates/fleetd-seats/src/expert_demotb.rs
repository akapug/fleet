use crate::expert_sources::shingles;
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// The line that ends the part an agent reads after every summary.
const HEAD_END: &str = "=== END OF THE HEAD. Below: the whole texts, read where a question or a change needs them ===";
const MUST_BYTES: usize = 8_000;
const TRIED_BYTES: usize = 20_000;
const CONTENTS_BYTES: usize = 9_000;
/// All the head may take: the owner's words, how it stands, the two lists and the contents.
pub(crate) const HEAD_BYTES: usize = 60_000;
/// Claude Code's Read cuts a line past 2,000 characters.
const LINE_BYTES: usize = 1_800;
/// One read of a memory file holds at most this many bytes of its lines; the message names the ranges.
const READ_BYTES: usize = 25_000;

const MUST: [&str; 8] = ["must not", "must stay", "must keep", "never ", "do not ", "not to be ", "only when", "must be "];
const TRIED: [&str; 23] = ["refuted", "dropped", "reverted", "taken out", "taken back", "took back", "did not help", "does not help", "no gain", "not worth",
    "loses", "lost ", "undone", "wrong way", "left out", "did nothing", "rejected", "failed because", "instead of", "was tried", "tried ",
    "the cause", "the cure"];

/// A topic or an agent's name as one plain word.
pub(crate) fn slug(name: &str) -> String {
    let word: String = crate::experts::norm_topic(name).chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    word.split('-').filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-").chars().take(40).collect()
}

/// Where the memory of `name` lies: `expert-land` and `land` are one.
pub fn path(global: &Path, name: &str) -> PathBuf {
    let word = slug(name);
    global.join(".state/experts/memory").join(format!("{}.md", word.strip_prefix("expert-").unwrap_or(&word)))
}

/// Keep `text` as the memory of `name`. Another text that stood there stays beside it as `TOPIC.before.md`.
pub(crate) fn keep(global: &Path, name: &str, text: &str) -> Result<PathBuf, String> {
    let path = path(global, name);
    let fault = |e: &dyn std::fmt::Display| format!("its memory did not reach {}: {e}", path.display());
    match fleetd_infra::fs::read_regular(&path) {
        Ok(held) if held == text.as_bytes() => return Ok(path),
        Ok(_) => std::fs::rename(&path, path.with_extension("before.md")).map_err(|e| fault(&e))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir_all(path.parent().unwrap_or(global)).map_err(|e| fault(&e))?,
        Err(e) => return Err(fault(&e)),
    }
    fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| fault(&e))?;
    Ok(path)
}

/// The memory file of the agent `seat`: its topic's, its own name's, one it had before, or its conversation's.
fn of_seat(state_root: Option<&Path>, global: &Path, seat: &str, session: &str) -> Option<PathBuf> {
    let record = crate::carryoptin::record_of(state_root, global, seat).unwrap_or_default();
    let topic = record.get("expert").and_then(|e| e.get("topic")).and_then(Value::as_str).map(str::to_owned);
    let former = crate::record::former_names(global, seat, &crate::record::RosterView::default());
    let own = Some(session).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let mut all = topic.into_iter().chain([seat.to_owned()]).chain(former).map(|name| path(global, &name)).chain(own.map(|s| global.join(".state/experts/memory").join(format!("{s}.md"))));
    all.find(|p| p.is_file())
}

/// The reads that each fit one read: the `(first, last)` line numbers, 1-based and both ends in, of runs of `lines`
/// whose lengths and newlines stay within `READ_BYTES`. A line past that is a range of its own.
fn read_ranges(lines: &[&str]) -> Vec<(usize, usize)> {
    let (mut ranges, mut from, mut used) = (Vec::new(), 0usize, 0usize);
    for (at, line) in lines.iter().enumerate() {
        let cost = line.len() + 1;
        if cost > READ_BYTES {
            if used > 0 {
                ranges.push((from + 1, at));
            }
            ranges.push((at + 1, at + 1));
            from = at + 1;
            used = 0;
            continue;
        }
        if used + cost > READ_BYTES {
            ranges.push((from + 1, at));
            from = at;
            used = 0;
        }
        used += cost;
    }
    if used > 0 {
        ranges.push((from + 1, lines.len()));
    }
    ranges
}

/// What the start after a summary says to an agent that has a memory file; None for any other.
pub fn after_summary(global: &Path, seat: &str, session: &str) -> Option<String> {
    let path = of_seat(None, global, seat, session)?;
    let text = fleetd_infra::fs::read_regular(&path).ok()?;
    let whole = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = whole.lines().collect();
    let head = lines.iter().position(|l| *l == HEAD_END);
    let part = match head {
        Some(at) => format!("lines 1 to {} whole; where they do not hold a whole answer, read the lines their list and their [N] marks name before you answer or change anything", at + 1),
        None => "it whole".to_owned(),
    };
    // The reads are of the head the message names; the whole texts below it are read where a question needs them.
    let reads = read_ranges(&lines[..head.map_or(lines.len(), |at| at + 1)]);
    let slices = if reads.is_empty() {
        "Read in slices of at most 25,000 characters, so nothing is cut.".to_owned()
    } else {
        let named = reads.iter().enumerate().map(|(i, (a, b))| {
            let range = format!("{a}-{b}");
            if i == 0 { format!("lines {range}") } else { range }
        }).collect::<Vec<_>>().join(", ");
        format!("Read in these reads: {named}, each a slice of at most 25,000 characters, so nothing is cut.")
    };
    Some(format!("[fleet expert] FIRST, before other work: your memory of your area is a file, and your summary does not hold it. Read {} again: {part}. {slices} Where your own later work says otherwise, that holds.", path.display()))
}

/// What the summary itself is asked of an agent that has a memory file.
pub fn in_summary(state_root: Option<&Path>, global: &Path, seat: &str, session: &str) -> Option<String> {
    let path = of_seat(state_root, global, seat, session)?;
    Some(format!("This agent's memory of its area is the file {}. Never fold into the summary what it read there: name the file, and keep what the agent learned, decided and promised since that the file does not hold.", path.display()))
}

/// The whole texts under the head, and where each begins.
#[derive(Default)]
pub(crate) struct Rest {
    pub text: String,
    /// The byte a block's heading begins at, and its title.
    pub marks: Vec<(usize, String)>,
}

/// A long line in its sentences.
fn sentences(line: &str) -> Vec<&str> {
    let line = line.trim();
    if line.len() <= 420 { return vec![line]; }
    let bytes = line.as_bytes();
    let (mut out, mut from) = (Vec::new(), 0);
    for at in 0..bytes.len().saturating_sub(2) {
        if b".;:!?)".contains(&bytes[at]) && bytes[at + 1] == b' ' && (bytes[at + 2].is_ascii_uppercase() || bytes[at + 2].is_ascii_digit() || b"(`*".contains(&bytes[at + 2])) {
            out.push(line[from..=at].trim());
            from = at + 1;
        }
    }
    out.push(line[from..].trim());
    out
}

/// The sentences of `lines` that say one of `words`, those with the most evidence first until `most` bytes are full, in the order they
/// stand; none that repeats one of `seen`. Each with the index of its line.
fn pick<'a>(lines: &[&'a str], words: &[&str], most: usize, seen: &mut Vec<HashSet<u64>>) -> Vec<(usize, &'a str)> {
    let mut found: Vec<(usize, usize, &str)> = Vec::new();
    for (at, line) in lines.iter().enumerate().filter(|(_, l)| !l.starts_with('#')) {
        for said in sentences(line).into_iter().filter(|s| (50..=700).contains(&s.len())) {
            let low = said.to_lowercase();
            let hits = words.iter().filter(|w| low.contains(**w)).count().min(3);
            // A number, a sha or a job's id: what a claim stands on.
            let proof = said.split_whitespace().filter(|w| w.bytes().any(|b| b.is_ascii_digit())).count().min(4);
            if hits > 0 { found.push((hits * 10 + proof * 7, at, said)); }
        }
    }
    found.sort_by_key(|(score, _, _)| std::cmp::Reverse(*score));
    let (mut taken, mut used) = (Vec::new(), 0);
    for (_, at, said) in found {
        let own = shingles(said);
        if used + said.len() + 16 > most || own.len() < 5 || seen.iter().any(|s| own.intersection(s).count() * 3 > own.len().min(s.len())) { continue; }
        used += said.len() + 16;
        seen.push(own);
        taken.push((at, said));
    }
    taken.sort_by_key(|(at, _)| *at);
    taken
}

/// The memory as one text: a head to read whole after every summary, then `rest`. The head's lines name the lines below they
/// come from. `words` are the owner's, `stands` one line a row.
pub(crate) fn with_head(title: &str, words: &[String], stands: &[String], rest: &Rest) -> String {
    let lines: Vec<&str> = rest.text.lines().collect();
    // Where each line of the rest lands once the long ones are broken, and which one each mark names.
    let (mut lands, mut below, mut starts, mut byte) = (Vec::new(), Vec::new(), Vec::new(), 0);
    for line in &lines {
        lands.push(below.len());
        starts.push(byte);
        byte += line.len() + 1;
        let mut left = *line;
        while left.len() > LINE_BYTES {
            let end = crate::experts::floor_char(left, LINE_BYTES);
            let end = left[..end].rfind(' ').filter(|at| *at > end / 2).unwrap_or(end);
            below.push(&left[..end]);
            left = left[end..].trim_start();
        }
        below.push(left);
    }
    let mut seen = Vec::new();
    let tried = pick(&lines, &TRIED, TRIED_BYTES, &mut seen);
    let must = pick(&lines, &MUST, MUST_BYTES, &mut seen);
    let mut contents: Vec<(usize, String)> = Vec::new();
    let mut used = 0;
    for (byte, name) in &rest.marks {
        let name = &name[..crate::experts::floor_char(name, 110)];
        used += name.len() + 16;
        if used > CONTENTS_BYTES { break; }
        contents.push((starts.partition_point(|s| s < byte), name.to_owned()));
    }
    // Every entry of the head is one line, so its length is known before a line below is named.
    let head = 9 + words.len() + stands.len() + must.len() + tried.len() + contents.len();
    let line = |at: usize| head + lands.get(at).copied().unwrap_or(0) + 1;
    let mut out = format!("{title}\nRead lines 1 to {head} whole, again after every summary. [N] is the line below that holds the whole text.\n## 1. THE OWNER'S WORDS, word for word, oldest first\n");
    for w in words { let _ = writeln!(out, "{w}"); }
    out.push_str("## 2. HOW IT STANDS, row by row, and who holds it\n");
    for s in stands { let _ = writeln!(out, "{s}"); }
    out.push_str("## 3. WHAT MUST NOT BREAK\n");
    for (at, said) in must { let _ = writeln!(out, "- {} [{}]", said.trim_start_matches(['-', '*', ' ']), line(at)); }
    out.push_str("## 4. TRIED, DROPPED, FOUND: what was tried and what came of it\n");
    for (at, said) in tried { let _ = writeln!(out, "- {} [{}]", said.trim_start_matches(['-', '*', ' ']), line(at)); }
    out.push_str("## 5. WHERE THE REST IS, by its line in this file\nA row whole: fab task show ID --comments. A job: fab job log JOB. A conversation: cv show ID. A commit: git show SHA.\n");
    for (at, name) in contents { let _ = writeln!(out, "- {}: {name}", line(at)); }
    let _ = writeln!(out, "{HEAD_END}");
    out.push_str(&below.join("\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        /// A scratch dir holding `seat`'s memory file `text` at `<dir>/.state/experts/memory/<seat>.md`.
        fn with_memory(label: &str, seat: &str, text: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("fleetd-seats-memory-{label}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            let dir = path.join(".state/experts/memory");
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            std::fs::write(dir.join(format!("{seat}.md")), text).expect("write memory file");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// The `(first, last)` line numbers the message's "in these reads" names.
    fn named_reads(said: &str) -> Vec<(usize, usize)> {
        let list = said.split("in these reads: ").nth(1).and_then(|s| s.split(", each a slice").next()).expect("the reads are named");
        list.split(", ").map(|r| {
            let (a, b) = r.trim_start_matches("lines ").split_once('-').expect("a line range");
            (a.parse().unwrap(), b.parse().unwrap())
        }).collect()
    }

    #[test]
    fn the_reads_name_the_ranges_that_each_fit_one_read() {
        // A 60,000-character head: three reads that touch and cover the file to its end.
        let head = format!("{}\n", "l".repeat(999)).repeat(60);
        assert_eq!(head.len(), 60_000);
        let td = TempDir::with_memory("sixty", "box", &head);
        let said = after_summary(&td.path, "box", "s1").expect("a memory file gives a message");
        assert_eq!(named_reads(&said), vec![(1, 25), (26, 50), (51, 60)], "{said}");
    }

    #[test]
    fn a_short_memory_is_one_read_and_no_file_is_nothing() {
        let td = TempDir::with_memory("short", "box", "alpha\nbeta\ngamma\n");
        let said = after_summary(&td.path, "box", "s1").expect("a memory file gives a message");
        assert_eq!(named_reads(&said), vec![(1, 3)], "{said}");
        assert!(after_summary(&td.path, "ghost", "s2").is_none(), "an agent without a file gets nothing");
    }

    #[test]
    fn the_reads_stop_at_the_head_when_whole_texts_stand_below() {
        // The head is lines 1 to 31 (HEAD_END on 31); 40 whole-text lines stand below it and no read passes 31.
        let line = format!("{}\n", "l".repeat(999));
        let mut text = line.repeat(30);
        text.push_str(HEAD_END);
        text.push('\n');
        text.push_str(&line.repeat(40));
        let td = TempDir::with_memory("below", "box", &text);
        let said = after_summary(&td.path, "box", "s1").expect("a memory file gives a message");
        assert!(said.contains("lines 1 to 31 whole"), "{said}");
        assert_eq!(named_reads(&said), vec![(1, 25), (26, 31)], "{said}");
    }

    #[test]
    fn the_head_names_the_lines_the_whole_texts_stand_on() {
        let long = format!("A long line. {}", "word after word ".repeat(300));
        let mut rest = Rest::default();
        for (title, body) in [("A row", long.as_str()), ("A report", "- Waiting 60 s for a warm folder was refuted: 21,000 s saved, 35,000 s wasted (job_1).\n- The key must not lie in the shared folder, whoever asks for it there.")] {
            rest.marks.push((rest.text.len(), title.to_owned()));
            let _ = writeln!(rest.text, "### {title}\n{body}");
        }
        let text = with_head("What we know", &["- \"go\"".to_owned()], &["- task/1 [open]".to_owned()], &rest);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.iter().all(|l| l.len() <= LINE_BYTES), "a reader's tool cuts a longer line");
        let end = lines.iter().position(|l| *l == HEAD_END).unwrap();
        assert!(lines[1].contains(&format!("lines 1 to {} whole", end + 1)), "{text}");
        for (said, part) in [("- Waiting 60 s for a warm folder was refuted", "## 4"), ("- The key must not lie", "## 3")] {
            let at = lines.iter().position(|l| l.starts_with(said)).unwrap();
            assert!(at < end && lines[..at].iter().rev().find(|l| l.starts_with("## ")).unwrap().starts_with(part), "{text}");
            let named: usize = lines[at].rsplit('[').next().unwrap().trim_end_matches(']').parse().unwrap();
            assert!(lines[named - 1].starts_with(said), "line {named} is {:?}", lines[named - 1]);
        }
        let at = lines.iter().find_map(|l| l.strip_suffix(": A report")?.strip_prefix("- ")?.parse::<usize>().ok()).unwrap();
        assert_eq!(lines[at - 1], "### A report");
    }
}
