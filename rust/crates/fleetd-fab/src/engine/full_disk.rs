//! What an ended job's log says of a full disk.

use fleetd_infra::regex::Regex;
use std::sync::LazyLock;

/// In any case: a Go program writes it small.
const NO_SPACE_PHRASE: &[u8] = b"No space left on device";

fn is_word_byte(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }

fn find_word_token(line: &[u8], start: usize, token: &[u8]) -> Option<usize> {
    if token.is_empty() || start + token.len() > line.len() { return None; }
    (start..=line.len() - token.len()).find(|&i| {
        &line[i..i + token.len()] == token
            && (i == 0 || !is_word_byte(line[i - 1]))
            && (i + token.len() == line.len() || !is_word_byte(line[i + token.len()]))
    }).map(|i| i + token.len())
}

fn find_linker_token_end(line: &[u8]) -> Option<usize> {
    let mut best = [&b"ld"[..], b"lld", b"mold", b"collect2", b"rust-lld", b"linking with"]
        .into_iter().filter_map(|tok| find_word_token(line, 0, tok)).min();
    for i in 0..line.len().saturating_sub(3) {
        if &line[i..i + 3] == b"ld." && (i == 0 || !is_word_byte(line[i - 1])) && is_word_byte(line[i + 3]) {
            let mut j = i + 3;
            while j < line.len() && is_word_byte(line[j]) { j += 1; }
            best = Some(best.map_or(j, |b| b.min(j)));
            break;
        }
    }
    best
}

fn line_is_disk_full(line: &[u8]) -> bool {
    line.windows(NO_SPACE_PHRASE.len()).any(|w| w.eq_ignore_ascii_case(NO_SPACE_PHRASE))
        || find_word_token(line, 0, b"ENOSPC").is_some()
        || find_linker_token_end(line).is_some_and(|from| {
            [&b"Bus error"[..], b"signal 7", b"signal: 7", b"SIGBUS"].iter().any(|tok| find_word_token(line, from, tok).is_some())
        })
}

pub fn disk_full_line(log: &[u8]) -> Option<String> {
    log.split(|&b| b == b'\n').rev().find(|raw| line_is_disk_full(raw))
        .map(|raw| String::from_utf8_lossy(raw).trim().chars().take(200).collect())
}

/// A line that is a red of the change itself, whatever else stands in the log: a compiler's error with its code or its
/// place, a failed test, a broken assertion. scripts/land-room holds the same words (OWN_RED), and
/// tests/fixtures/full_disk_logs.json is read by the tests of both.
const OWN_RED: &str = r"\berror\[E\d|\berror TS\d|\bFAIL(?:ED)?\b|\bpanicked at\b|\bAssertionError\b|^\s*(?:Syntax|Indentation|Import|ModuleNotFound|Name|Type|Attribute)Error\b|^\S+:\d+(?::\d+)?: (?:fatal )?error\b|^(?:vet: )?\S+\.go:\d+:\d+: ";

/// Why `log` is no verdict: its command ended on a full disk and on nothing else. None when it says no such thing, and also
/// when it names a red of the change's own beside it, or an `error` whose lines name no full disk: neither may hide behind
/// the words of a full disk that a test printed or that the node's own runner met afterwards.
pub fn full_disk_end(log: &[u8]) -> Option<String> {
    static RED: LazyLock<Regex> = LazyLock::new(|| Regex::new(OWN_RED).expect("a fixed pattern"));
    disk_full_line(log)?;
    let (mut why, mut unexplained) = (None, false);
    // What the node's own runner says of its slots and its files is not the command's.
    for raw in log.split(|&b| b == b'\n').filter(|l| !l.starts_with(b"fabd-")) {
        let line = String::from_utf8_lossy(raw);
        // First: a compiler's error can itself hold the words of a full disk.
        if RED.is_match(&line) { return None; }
        if line_is_disk_full(raw) { (why, unexplained) = (Some(raw), false); continue; }
        if unexplained && (line.starts_with("error") || line.trim_start().starts_with("--> ")) { return None; }
        // What cargo and rustc add once a build has failed says nothing of why.
        if line.starts_with("error") { unexplained = !["could not compile", "aborting due to", "build failed"].iter().any(|w| line.contains(w)); }
    }
    why.filter(|_| !unexplained).and_then(disk_full_line)
}
