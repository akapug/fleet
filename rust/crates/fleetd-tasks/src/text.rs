
pub const TEXT_MAX: usize = 600;

pub fn field(value: &str) -> String {
    cut(&collapse(value), TEXT_MAX)
}

/// Python's `" ".join(value.split())`: the words between runs of Python's whitespace, which is Rust's
/// `char::is_whitespace` and the separators U+001C to U+001F, joined by single spaces. Not cut.
pub fn collapse(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The first `n` characters.
pub fn cut(s: &str, n: usize) -> String { s.chars().take(n).collect() }

pub fn sentence(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        return s.to_owned();
    }
    let end = (0..n.min(chars.len())).rev().find(|i| ".!?".contains(chars[*i])).or_else(|| (0..n.min(chars.len())).rev().find(|i| chars[*i].is_whitespace()));
    match end {
        Some(i) if ".!?".contains(chars[i]) => chars[..=i].iter().collect(),
        Some(i) => format!("{}…", chars[..i].iter().collect::<String>()),
        None => format!("{}…", chars[..n.min(chars.len())].iter().collect::<String>()),
    }
}

/// An OS error's reason alone (Python's strerror).
pub fn strerror(e: &std::io::Error) -> String {
    let mut s = e.to_string();
    if let Some(i) = s.rfind(" (os error ") { s.truncate(i); }
    s
}

pub use fleetd_infra::text::{ascii, repr};

pub fn scrub(s: &str) -> String { s.chars().filter(|c| *c == '\t' || !crate::notes::refused(*c)).collect() }

pub fn clip(s: &str, cap: usize) -> String {
    if s.len() <= cap { return s.to_owned(); }
    let mut end = cap;
    while end > 0 && !s.is_char_boundary(end) { end -= 1; }
    format!("{}…", &s[..end])
}

fn is_word(c: char) -> bool { c.is_alphanumeric() || c == '_' }
fn is_lower_hex(b: u8) -> bool { b.is_ascii_digit() || (b'a'..=b'f').contains(&b) }

/// Maximal runs of word characters, with their byte offsets.
fn runs(text: &str) -> Vec<(usize, &str)> {
    let (mut out, mut start) = (Vec::new(), None);
    for (i, c) in text.char_indices() {
        match (is_word(c), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => { out.push((s, &text[s..i])); start = None; }
            _ => {}
        }
    }
    if let Some(s) = start { out.push((s, &text[s..])); }
    out
}

const FILE_EXTS: [&str; 17] = [
    "py", "json", "jsonl", "md", "toml", "sh", "yaml", "yml", "txt", "ts", "js", "rs", "log",
    "lock", "cfg", "ini", "go",
];

pub fn specific(reason: &str) -> bool {
    // a path: (?:^|[\s(])(?:/|~/|\./)[\w./-]+  and  a flag: \s--[\w-]
    for (i, c) in reason.char_indices() {
        if c.is_whitespace()
            && reason[i + c.len_utf8()..]
                .strip_prefix("--")
                .is_some_and(|t| t.starts_with(|x| is_word(x) || x == '-'))
        {
            return true;
        }
        if i == 0 || reason[..i].ends_with(|x: char| x.is_whitespace() || x == '(') {
            let rest = &reason[i..];
            if ["~/", "./", "/"].iter().any(|lead| {
                rest.strip_prefix(lead).is_some_and(|t| t.starts_with(|x| is_word(x) || "./-".contains(x)))
            }) {
                return true;
            }
        }
    }
    // a command: `[^`]+`, or a quoted string: "[^"]{3,}" or '[^']{3,}'
    if reason.find('`').is_some_and(|open| reason[open + 1..].find('`').is_some_and(|close| close > 0))
        || ['"', '\''].iter().any(|&q| {
            let parts: Vec<&str> = reason.split(q).collect();
            parts.len() >= 3 && parts[1..parts.len() - 1].iter().step_by(2).any(|s| s.chars().count() >= 3)
        })
    {
        return true;
    }
    runs(reason).into_iter().any(|(at, run)| {
        // a count: \b\d+\b; a sha: \b[0-9a-f]{7,40}\b; a job: job_[0-9a-f]{6,}
        run.bytes().all(|b| b.is_ascii_digit())
            || ((7..=40).contains(&run.len()) && run.bytes().all(is_lower_hex))
            || run.split("job_").skip(1).any(|t| t.bytes().take_while(|b| is_lower_hex(*b)).count() >= 6)
            // a file: \b[\w.-]+\.(?:ext)\b
            || (FILE_EXTS.contains(&run)
                && at >= 2
                && reason[..at].ends_with('.')
                && reason[..at - 1].chars().last().is_some_and(|c| is_word(c) || c == '.' || c == '-'))
            // an id: (?:task|fleet|hl|goal|row)/\d+ and LAND\s*\d+
            || (["task", "fleet", "hl", "goal", "row"].contains(&run)
                && reason[at + run.len()..].strip_prefix('/').is_some_and(|t| t.starts_with(|c: char| c.is_ascii_digit())))
            || (run == "LAND" && reason[at + 4..].trim_start().starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// The word-runs of `note` that are a chat row id's shape: 8 to 64 lowercase hex
/// (`fleetd_chat::render::is_row_id`, the id `fleet chat read` prints). A typed receipt's hex
/// (`chat:ID`, `msg:ID`, `#room <hex>`) is such a run; whether one is POSTED is the chat store's
/// answer, which the caller asks — this scan only finds the candidates.
pub fn hex_ids(note: &str) -> Vec<String> {
    runs(note)
        .into_iter()
        .filter(|(_, run)| {
            (8..=64).contains(&run.len())
                && run.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .map(|(_, run)| run.to_owned())
        .collect()
}

/// Every job-id or file token of `note` — the pointer half of a `measured` close's evidence, the things the measurement ran or wrote — empty when it names none.
pub fn job_or_file_tokens(note: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |token: String, out: &mut Vec<String>| {
        if !out.iter().any(|t| t == &token) { out.push(token); }
    };
    for (i, _) in note.char_indices() {
        if i == 0 || note[..i].ends_with(|x: char| x.is_whitespace() || x == '(') {
            let rest = &note[i..];
            if let Some(lead) = ["~/", "./", "/"].iter().find(|lead| rest.starts_with(**lead)) {
                let tail = &rest[lead.len()..];
                if tail.starts_with(|x| is_word(x) || "./-".contains(x)) {
                    let end = tail.find(|c: char| !(is_word(c) || c == '.' || c == '/' || c == '-')).unwrap_or(tail.len());
                    let stem = tail[..end].trim_end_matches('.');
                    if stem.chars().any(|c| !(c == '.' || c == '/' || c == '-')) {
                        push(format!("{lead}{stem}"), &mut out);
                    }
                }
            }
        }
    }
    for (at, run) in runs(note) {
        // a job: job_[0-9a-f]{6,}
        if let Some(hex) = run.split("job_").skip(1).find(|t| t.bytes().take_while(|b| is_lower_hex(*b)).count() >= 6) {
            let end = hex.bytes().take_while(|b| is_lower_hex(*b)).count();
            push(format!("job_{}", &hex[..end]), &mut out);
        }
        // a file: \b[\w.-]+\.(?:ext)\b — the file as cited, back to the last separator before its extension
        if FILE_EXTS.contains(&run) && at >= 2 && note[..at].ends_with('.') && note[..at - 1].chars().last().is_some_and(|c| is_word(c) || c == '.' || c == '-') {
            let stem = note[..at - 1].rfind(|c: char| !(is_word(c) || c == '.' || c == '-')).map_or(0, |p| p + 1);
            push(note[stem..at + run.len()].to_owned(), &mut out);
        }
    }
    out
}

/// Whether `text` names any of the pointers a `measured` close cites ([`job_or_file_tokens`]'s output):
/// one of them stands in the row's words, so a job id or a file the row's own text holds is the row
/// naming it.
pub fn job_or_file_in(text: &str, pointers: &[String]) -> bool {
    pointers.iter().any(|token| text.contains(token))
}

const VERDICT_WORDS: &str = "done fixed ok okay complete completed finished resolved closed handled addressed sorted verified tested \
checked works working good great perfect fine yes n/a na none nothing no not needed required necessary further action todo to \
do anymore any more left remaining remains everything all set this that it is was has been now already just simply basically \
really very quite totally fully completely 100 percent thanks thank you the and or but with for in on at by as per above below \
so we i have had did does see comment comments note notes";

pub fn bare_verdict(reason: &str) -> bool {
    if specific(reason) { return false; }
    let lower = reason.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '/' || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    !words.is_empty() && words.len() <= 6 && words.iter().all(|w| VERDICT_WORDS.split_whitespace().any(|v| v == *w))
}

pub fn land_cited(text: &str) -> bool {
    let lower = text.to_lowercase();
    runs(&lower).into_iter().any(|(at, run)| {
        (run == "landed" && !lower[..at].ends_with("not ") && !lower[..at].ends_with("never "))
            || (run == "land" && {
                let tail = &lower[at + 4..];
                let trimmed = tail.trim_start();
                trimmed.len() < tail.len() && trimmed.starts_with(|c: char| c.is_ascii_digit())
            })
    })
}

pub fn fold_named(reason: &str) -> Option<String> {
    let lower = reason.to_lowercase();
    for phrase in ["superseded by", "duplicate of", "dup of", "folded into", "merged into"] {
        let mut from = 0;
        while let Some(found) = lower[from..].find(phrase) {
            let at = from + found;
            from = at + phrase.len();
            if at > 0 && lower[..at].ends_with(is_word) { continue; }
            let rest = lower[from..].trim_start();
            if rest.len() == lower[from..].len() { continue; }
            let id: String = rest.chars().take_while(|c| is_word(*c) || "./-".contains(*c)).collect();
            let Some((prefix, n)) = id.split_once('/') else { continue; };
            if !prefix.starts_with(|c: char| c.is_ascii_lowercase())
                || n.is_empty()
                || n.starts_with('0')
                || !n.bytes().all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let win_start = lower[..at].char_indices().rev().nth(24 + 12 - 1).map_or(0, |(i, _)| i);
            if !runs(&lower[win_start..at]).iter().any(|(_, w)| ["not", "never", "isn", "wasn", "longer"].contains(w)) {
                return Some(id);
            }
        }
    }
    None
}

const COMMIT_WORDS: [&str; 11] = [
    "sha", "commit", "tip", "landed", "land", "merged", "pushed", "built", "gated", "fixed in", "fix",
];

/// The COMMIT_WORDS word `head` ends with (singular or `s`), and the byte length it spans: the word's own length, or one
/// more when the `s` plural is the tail.
fn commit_word_tail(head: &str) -> Option<usize> {
    COMMIT_WORDS
        .iter()
        .filter_map(|&w| {
            if head.strip_suffix('s').is_some_and(|h| h.ends_with(w)) { Some(w.len() + 1) }
            else if head.ends_with(w) { Some(w.len()) }
            else { None }
        })
        .max()
}

fn strip_chat_citations(note: &str) -> String {
    let bytes = note.as_bytes();
    let (mut out, mut i) = (String::with_capacity(note.len()), 0);
    while i < bytes.len() {
        if let Some(end) = end_chat_hash(bytes, i).or_else(|| end_chat_word(bytes, i)) {
            out.push(' ');
            i = end;
            continue;
        }
        let ch_len = note[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&note[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// ASCII-lowercase byte compare of `bytes[at..at+word.len()]` against `word` (word is ASCII).
fn ascii_starts(bytes: &[u8], at: usize, word: &str) -> bool {
    let w = word.as_bytes();
    bytes.len() >= at + w.len() && bytes[at..at + w.len()].eq_ignore_ascii_case(w)
}

fn skip_ident(bytes: &[u8], mut j: usize) -> usize {
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'.' | b'-')) {
        j += 1;
    }
    j
}

/// End byte past an 8-to-64 ASCII hex run in `bytes` starting at `at`, or None.
fn end_hex_receipt(bytes: &[u8], at: usize) -> Option<usize> {
    let run = bytes[at.min(bytes.len())..].iter().take_while(|b| b.is_ascii_hexdigit()).count().min(64);
    (8..=64).contains(&run).then_some(at + run)
}

fn end_chat_word(bytes: &[u8], at: usize) -> Option<usize> {
    for word in ["chat_id", "chat-id", "chat", "msg"] {
        if !ascii_starts(bytes, at, word) { continue; }
        let p = at + word.len();
        let p = if ascii_starts(bytes, p, "_id:") { p + 4 }
            else if matches!(bytes.get(p), Some(b':' | b'/')) { p + 1 }
            else { continue; };
        let j = skip_ident(bytes, p);
        let hex_at = if bytes.get(j) == Some(&b'/') { j + 1 } else { p };
        if let Some(end) = end_hex_receipt(bytes, hex_at) { return Some(end); }
    }
    None
}

fn end_chat_hash(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'#') || !bytes.get(at + 1).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let j = skip_ident(bytes, at + 2);
    let mut k = j;
    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') { k += 1; }
    (k > j).then(|| end_hex_receipt(bytes, k)).flatten()
}

/// End byte past a driver transcript filename at `at` — `driver.` then a body of filename-safe words (`[A-Za-z0-9._-]`) then `.log` — or None.
fn end_driver_log(bytes: &[u8], at: usize) -> Option<usize> {
    if !ascii_starts(bytes, at, "driver.") {
        return None;
    }
    let body = at + "driver.".len();
    let mut k = body;
    while k < bytes.len() && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'_' | b'.' | b'-')) {
        if k > body && ascii_starts(bytes, k, ".log") {
            // A filename ends at `.log`; the byte after it (a word char, `.` or `-`) would make it a longer name.
            let end = k + ".log".len();
            return match bytes.get(end) {
                None => Some(end),
                Some(&b) if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-') => None,
                _ => Some(end),
            };
        }
        k += 1;
    }
    None
}

/// Each driver transcript filename in `note` replaced by one space, every byte outside a match kept as `note` had it —
/// the same substitution `strip_chat_citations` makes, so a log reference never leaves a commit-shaped token behind.
fn strip_driver_logs(note: &str) -> String {
    let bytes = note.as_bytes();
    let (mut out, mut i) = (String::with_capacity(note.len()), 0);
    while i < bytes.len() {
        if let Some(end) = end_driver_log(bytes, i) {
            out.push(' ');
            i = end;
            continue;
        }
        let ch_len = note[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&note[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// End byte past a release/version sha reference (`release <sha>`, `live release <sha>`, `version <sha>`, `release:<sha>`, `version:<sha>`, case-insensitive) at `at`, or None.
fn end_release_ref(bytes: &[u8], at: usize) -> Option<usize> {
    if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
        return None;
    }
    for word in ["release", "version"] {
        if !ascii_starts(bytes, at, word) {
            continue;
        }
        let mut p = at + word.len();
        let sep_start = p;
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t' | b':' | b'=') {
            p += 1;
        }
        if p == sep_start {
            continue;
        }
        let hex_len = bytes[p..].iter().take_while(|b| b.is_ascii_hexdigit()).count();
        let end = p + hex_len;
        let boundary_ok = bytes
            .get(end)
            .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'-');
        if (7..=64).contains(&hex_len) && boundary_ok {
            return Some(end);
        }
    }
    None
}

/// Replace each release/version sha reference in `note` with one space, leaving every other byte unchanged.
fn strip_release_refs(note: &str) -> String {
    let bytes = note.as_bytes();
    let (mut out, mut i) = (String::with_capacity(note.len()), 0);
    while i < bytes.len() {
        if let Some(end) = end_release_ref(bytes, i) {
            out.push(' ');
            i = end;
            continue;
        }
        let ch_len = note[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&note[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// The commit-shape checks both arms share: a run of 7 to 64 hex digits, not followed by `-` (a trailing `-` makes it a
/// longer word, e.g. `sha-abc1234`).
fn sha_run_ok(lower: &str, at: usize, run: &str) -> bool {
    (7..=64).contains(&run.len())
        && run.bytes().all(|b| b.is_ascii_hexdigit())
        && !lower[at + run.len()..].starts_with('-')
}

fn bare_sha_at(lower: &str, at: usize, run: &str) -> bool {
    sha_run_ok(lower, at, run)
        && !run.bytes().all(|b| b.is_ascii_digit())
        && !lower[..at].ends_with([':', '-'])
        && lower[..at].chars().next_back().is_none_or(|c| !is_word(c))
}

fn strip_quoted_spans(note: &str) -> String {
    let mut out = String::with_capacity(note.len());
    let mut rest = note;
    while let Some(open) = rest.find('"') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('"') {
            out.push(' ');
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn seen_tail(note: &str) -> Option<&str> {
    let bytes = note.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = note[from..].find("SEEN:") {
        let at = from + rel;
        let left_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric() && bytes[at - 1] != b'_';
        if left_ok {
            return Some(&note[at..]);
        }
        from = at + "SEEN:".len();
    }
    None
}

fn strip_after_seen(note: &str) -> &str {
    match seen_tail(note) {
        Some(tail) => &note[..note.len() - tail.len()],
        None => note,
    }
}

fn strip_for_citations(note: &str) -> String {
    let unquoted = strip_quoted_spans(note);
    let pre_seen = strip_after_seen(&unquoted);
    strip_release_refs(&strip_chat_citations(&strip_driver_logs(pre_seen))).to_lowercase()
}

pub fn cited(note: &str) -> Vec<String> {
    let lower = strip_for_citations(note);
    let mut out: Vec<String> = Vec::new();
    for (at, run) in runs(&lower) {
        if !sha_run_ok(&lower, at, run) {
            continue;
        }
        // COMMIT_NAMED: the separator run `[-:=/_\s]+` then the digits, the whole preceded by a non-word `(?<![\w])`.
        let head = lower[..at].trim_end_matches(|c: char| c.is_whitespace() || "-:=/_".contains(c));
        let named = head.len() < at
            && commit_word_tail(head).is_some_and(|n| head[..head.len() - n].chars().next_back().is_none_or(|c| !is_word(c)));
        // COMMIT_CITED: standing alone, not all-digit (bare_sha_at).
        if (named || bare_sha_at(&lower, at, run)) && !out.iter().any(|t| t == run) {
            out.push(run.to_owned());
        }
    }
    out
}

/// Whether `note` cites a BARE commit-shaped sha — the shape a chat message id is mistaken for: a 7-to-64 hex run standing alone, not all digits, after the quote, `SEEN`-tail, driver-log, typed-chat, and release/version strips.
pub fn cites_bare_sha(note: &str) -> bool {
    let lower = strip_for_citations(note);
    runs(&lower).into_iter().any(|(at, run)| bare_sha_at(&lower, at, run))
}

pub fn commit_cited(note: &str) -> bool { !cited(note).is_empty() }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_is_specific_when_a_reader_can_check_it() {
        for yes in [
            "see /tmp/x",
            "edited follow.py",
            "ran `fab test`",
            "3 tests",
            "task/12 holds it",
            "job_abcdef12",
            "at abc1234",
            "said \"no rows\"",
            "pass --all",
        ] {
            assert!(specific(yes), "{yes}");
        }
        for no in ["the doc now says it", "works now", "node-x"] {
            assert!(!specific(no), "{no}");
        }
    }

    #[test]
    fn verdicts_lands_folds_and_commits_parse_expected_phrases() {
        assert!(bare_verdict("done"));
        assert!(bare_verdict("Fixed, works now."));
        assert!(!bare_verdict("the alarm no longer fires"));
        assert!(land_cited("landed on main"));
        assert!(!land_cited("not landed yet"));
        assert!(land_cited("LAND 42 went out"));
        assert_eq!(fold_named("duplicate of task/12"), Some("task/12".into()));
        assert_eq!(fold_named("this is not a duplicate of task/12"), None);
        assert!(commit_cited("cure in 3fbd936e2f"));
        assert!(commit_cited("sha-abc1234"));
        assert!(!commit_cited("decide:deadbeef"));
        assert!(!commit_cited("pid 12345678"));
        assert!(commit_cited("commit 12345678"));
    }

    #[test]
    fn a_chat_receipt_is_never_read_as_a_commit_citation() {
        assert_eq!(cited("chat:room/abcdef12"), Vec::<String>::new());
        assert_eq!(cited("msg:deadbeef"), Vec::<String>::new());
        assert_eq!(cited("chat_id:cafebabe"), Vec::<String>::new());
        assert_eq!(cited("chat-id:0badf00d"), Vec::<String>::new());
        assert_eq!(cited("#fleet abcdef12"), Vec::<String>::new());
        // A chat receipt beside a real commit still reads the commit and only the commit.
        assert_eq!(cited("chat:room/abcdef12 landed 3fbd936e2f"), vec!["3fbd936e2f".to_owned()]);
        // A bare sha is still a commit; the strip only removes a typed chat receipt.
        assert!(commit_cited("landed 3fbd936e2f"));
        assert_eq!(cited("batch:abcdef12"), Vec::<String>::new());
        for rel in ["live release 85b45e6e0207", "LIVE RELEASE: 85b45e6e0207", "release 85b45e6e0207", "release:85b45e6e0207", "version 63dced346657"] {
            assert_eq!(cited(rel), Vec::<String>::new(), "{rel}");
            assert!(!cites_bare_sha(rel), "{rel}");
        }
        assert_eq!(
            cited("live release 85b45e6e0207 (holds fa91f99863fbb2948531b43f46ccb8a74e543d06)"),
            vec!["fa91f99863fbb2948531b43f46ccb8a74e543d06".to_owned()]
        );
        assert_eq!(cited("SEEN: live release 85b45e6e0207 (holds fa91f99863fbb2948531b43f46ccb8a74e543d06)"), Vec::<String>::new());
        assert_eq!(
            cited("fa91f99863fbb2948531b43f46ccb8a74e543d06 \"ref 799bf860ad4c\" SEEN: 1dfcd421fd19"),
            vec!["fa91f99863fbb2948531b43f46ccb8a74e543d06".to_owned()]
        );
    }

    #[test]
    fn a_driver_log_filename_is_never_read_as_a_commit_citation() {
        for blob_only in [
            "driver.pinned.0123456789ab.1734456789.log",
            "see driver.pinned.0123456789ab.1734456789.log",
            "driver.recovery.991.log",
            "driver.12-3-4.991.log",
            "driver.pinned.put-back.1734456789.log",
        ] {
            assert_eq!(cited(blob_only), Vec::<String>::new(), "{blob_only}");
            assert!(!commit_cited(blob_only), "{blob_only}");
            // A blob-only filename is never proof: the door is not even invoked.
            assert!(!cites_bare_sha(blob_only), "{blob_only}");
        }
        // A driver log beside a real commit still reads the commit and only the commit.
        assert_eq!(
            cited("landed 3fbd936e2f see driver.pinned.0123456789ab.1734456789.log"),
            vec!["3fbd936e2f".to_owned()]
        );
        assert!(commit_cited("cure abc1234def, driver.pinned.0123456789ab.1734456789.log"));
        // The strip is the filename, not a bare hex that merely sits beside one: a bare sha still reads.
        assert!(cites_bare_sha("agreed 9544ecae7b5f"));
        // A typed chat receipt beside a driver log reads neither as a commit.
        assert_eq!(cited("chat:room/abcdef12 driver.pinned.0123456789ab.1734456789.log"), Vec::<String>::new());
        // A word that merely starts with `driver` but is not a `.log` filename is left alone.
        assert!(commit_cited("drivers 3fbd936e2f"));
    }
}
