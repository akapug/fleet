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

/// What the start after a summary says to an agent that has a memory file; None for any other.
pub fn after_summary(global: &Path, seat: &str, session: &str) -> Option<String> {
    let path = of_seat(None, global, seat, session)?;
    let text = fleetd_infra::fs::read_regular(&path).ok()?;
    let part = match String::from_utf8_lossy(&text).lines().position(|l| l == HEAD_END) {
        Some(at) => format!("lines 1 to {} whole; where they do not hold a whole answer, read the lines their list and their [N] marks name before you answer or change anything", at + 1),
        None => "it whole".to_owned(),
    };
    Some(format!("[fleet expert] FIRST, before other work: your memory of your area is a file, and your summary does not hold it. Read {} again: {part}. Read in slices of at most 25,000 characters, so nothing is cut. Where your own later work says otherwise, that holds.", path.display()))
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
