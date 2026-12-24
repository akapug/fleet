//! A PRIOR-ART line the class-brief rule did not accept, rewritten in the form it does accept.
//!
//! A brief whose PRIOR-ART line named a file with no line number was told it "lacks 1 line: prior-art" and handed
//! an empty template. The line was there, so the author rewrote its words and met the same answer: one local seat
//! sent six refused briefs for two builders in 62 s, five for another. The composer now says what the line lacks
//! and gives the author's own line back with only that part left open.
//!
//! The label may also stand inside a line, as in a one-line brief.
//!
//! Which briefs are refused stays with rules/class_brief.ts. Every open part is a <...> that rule refuses unfilled, so
//! sending the returned line unread is never enough.

use serde_json::Value;

/// The most characters of the author's own answer a refusal gives back; the rest of the refusal keeps its room.
const OWN_WORDS_MAX: usize = 900;
const OPEN_ATTEMPT: &str = "<sha what-it-tried>";

/// What a refusal says about a PRIOR-ART line that is there in another form.
#[derive(Debug, PartialEq)]
pub(super) struct Correction {
    /// What the line lacks, as a clause.
    pub wrong: String,
    /// The line to send instead: the author's words, with each part still owed as a <...>.
    pub line: String,
    /// The command that finds the part still owed; empty when none is.
    pub how: String,
}

/// The correction of the brief's own PRIOR-ART line; None when it has none, or none this module can improve on.
pub(super) fn correction(payload: &serde_json::Map<String, Value>, source_owed: bool, history_owed: bool) -> Option<Correction> {
    if !source_owed && !history_owed {
        return None;
    }
    let input = payload.get("tool_input")?;
    let said = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
    let (description, prompt) = (said("description"), said("prompt"));
    let mut own: Option<(Label, &str)> = None;
    let mut history: Option<(Label, &str)> = None;
    for (label, answer) in description.lines().chain(prompt.lines()).flat_map(answers) {
        if answer.is_empty() || answer.starts_with('<') {
            continue;
        }
        if label == Label::History {
            if history.is_none() {
                history = Some((label, answer));
            }
            continue;
        }
        let better = match own {
            None => true,
            Some((Label::Spaced, _)) if label == Label::Hyphened => true,
            Some((Label::Hyphened, prev)) if label == Label::Hyphened => {
                (!source_owed && !names_source(prev) && names_source(answer))
                    || (!history_owed && !names_history(prev) && names_history(answer))
            }
            _ => false,
        };
        if better {
            own = Some((label, answer));
        }
    }
    let (label, answer) = own?;
    let none_found = answer.get(..10).is_some_and(|head| head.eq_ignore_ascii_case("none-found"));
    let merge_history = !none_found && history_owed && !names_history(answer) && history.is_some();
    let answer_cap = if merge_history { OWN_WORDS_MAX / 2 } else { OWN_WORDS_MAX };
    let mut line = bounded_answer(answer, answer_cap, !source_owed && !none_found, !history_owed);
    let mut wrong = Vec::new();
    let mut how = Vec::new();
    if label == Label::Spaced {
        wrong.push("its label is PRIOR-ART with a hyphen".to_owned());
    }
    if none_found {
        if (history_owed && !names_history(answer)) || (source_owed && !answers_none_found(answer)) {
            wrong.push("none-found must name the git log command that found nothing".to_owned());
            line = format!("none-found <the git log command you ran> {}", line[10..].trim_start_matches([' ', ';', ',']));
            how.push(format!(
                "Run `git log origin/main --since=14.days --oneline -i -E --grep='{}'` first. A hit is your answer instead: \
                 `PRIOR-ART: <path:line> | earlier attempts: <sha what-it-tried>`.",
                search_words(description)
            ));
        }
    } else {
        if source_owed && !names_source(answer) {
            if answer.contains(":<") {
                wrong.push("a <...> in it is still to be filled".to_owned());
            } else if let Some(clean) = clean_path_line(answer) {
                wrong.push(format!("{clean} is followed by text that the rule does not accept"));
                line = match line.strip_prefix(&clean) {
                    Some(rest) => format!("{clean}{}", rest.trim_start_matches(|c: char| !c.is_whitespace())),
                    None => format!("{clean} | {line}"),
                };
            } else if let Some(path) = best_path(answer) {
                wrong.push(format!("{path} has no line number"));
                line = open_source(&line, path, ":<line>");
                how.push(match path.split_once(':') {
                    Some((sha, file)) => format!("`git grep -n <word> {sha} -- {file}` prints the line number."),
                    None if path.contains('/') => format!("`git grep -n <word> -- {path}` prints the line number."),
                    None => format!("`git grep -n <word> -- '*{path}'` prints its whole path and the line number."),
                });
            } else if let Some(sha) = words(answer).find(|w| is_commit(w)) {
                wrong.push(format!("it names commit {sha} but no file and line"));
                line = open_source(&line, sha, ":<path>:<line>");
                how.push(format!("`git show --stat {sha}` names its files; `git show {sha}` shows the lines."));
            } else {
                wrong.push("it names no file and line".to_owned());
                line = format!("<path:line> | {line}");
            }
        }
        if history_owed && !names_history(answer) {
            if let Some((_, attempts)) = history {
                wrong.push("PRIOR-ART-HISTORY is no line of its own, its words go on the PRIOR-ART line".to_owned());
                let open = if names_history(attempts) { String::new() } else { format!("{OPEN_ATTEMPT}; ") };
                let budget = OWN_WORDS_MAX.saturating_sub(line.chars().count()).max(120);
                let attempts = bounded_history(attempts, budget);
                line = format!("{line} | earlier attempts: {open}{attempts}");
            } else {
                wrong.push("it names no commit of an earlier attempt".to_owned());
                line = match line.split_once("earlier attempts:") {
                    Some((before, after)) => format!("{before}earlier attempts: {OPEN_ATTEMPT};{after}"),
                    None => format!("{line} | earlier attempts: {OPEN_ATTEMPT}"),
                };
                how.push("`git log --oneline -- <path>` lists the commits.".to_owned());
            }
        }
    }
    (!wrong.is_empty()).then(|| Correction {
        wrong: wrong.join("; "),
        line: format!("PRIOR-ART: {}", line.trim_end()),
        how: how.join(" "),
    })
}

fn bounded_answer(answer: &str, max_chars: usize, keep_source: bool, keep_history: bool) -> String {
    let mut out: String = answer.chars().take(max_chars).collect();
    if keep_source && !names_source(&out) {
        if let Some(src) = first_source_word(answer) {
            out = format!("{src} | {out}");
        }
    }
    if keep_history && !names_history(&out) {
        if let Some(sha) = find_commit(answer) {
            out = format!("{out} | {sha}");
        } else if has_history_search(answer) {
            out = format!("{out} | git log");
        }
    }
    out
}

fn bounded_history(attempts: &str, max_chars: usize) -> String {
    let mut out: String = attempts.chars().take(max_chars).collect();
    if names_history(attempts) && !names_history(&out) {
        if let Some(sha) = find_commit(attempts) {
            out = format!("{sha} {out}");
        } else if has_history_search(attempts) {
            out = format!("git log; {out}");
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Label {
    Hyphened,
    /// `PRIOR ART:`, which the rule does not read.
    Spaced,
    /// `PRIOR-ART-HISTORY:`, the name of the rule's check and never a line it reads.
    History,
}

/// Every PRIOR-ART answer of one line: the line's own label, then each `PRIOR-ART:` inside it.
fn answers(line: &str) -> impl Iterator<Item = (Label, &str)> {
    labelled(line).into_iter().chain(inline(line).map(|answer| (Label::Hyphened, answer)))
}

/// The answers of the `PRIOR-ART:` labels inside a line, in capitals, each up to the next other label: the rule's
/// `PRIOR_ART_INLINE`.
fn inline(line: &str) -> impl Iterator<Item = &str> {
    line.match_indices("PRIOR-ART").filter_map(move |(at, label)| {
        let inside_word = line[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        let rest = &line[at + label.len()..];
        let rest = rest.strip_prefix('`').unwrap_or(rest).trim_start_matches([' ', '\t']);
        let answer = rest.strip_prefix(':').filter(|_| !inside_word)?;
        Some(answer[..next_label(answer)].trim())
    })
}

/// Where the next label other than PRIOR-ART starts (`LAYER:`, `OPS:`), or the end of the text.
fn next_label(text: &str) -> usize {
    text.match_indices([' ', '\t'])
        .map(|(at, _)| at + 1)
        .find(|&at| {
            let rest = &text[at..];
            let name = rest.bytes().take_while(|b| b.is_ascii_uppercase() || *b == b'-').count();
            name >= 3 && !rest.starts_with(['-']) && !rest.starts_with("PRIOR-ART") && rest[name..].starts_with(':')
        })
        .unwrap_or(text.len())
}

/// The label and answer of one `PRIOR-ART:`-like line.
fn labelled(line: &str) -> Option<(Label, &str)> {
    let line = line.trim_start().trim_start_matches(['-', '*', '`', ' ', '\t']);
    let (label, answer) = line.split_once(':')?;
    let label = match label.trim_end_matches(['`', ' ', '\t']).to_ascii_uppercase().as_str() {
        "PRIOR-ART" => Label::Hyphened,
        "PRIOR ART" => Label::Spaced,
        "PRIOR-ART-HISTORY" => Label::History,
        _ => return None,
    };
    Some((label, answer.trim()))
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "`'\"(),;|<>".contains(c))
        .map(|word| word.trim_end_matches(['.', ':']))
        .filter(|word| !word.is_empty())
}

fn is_commit(word: &str) -> bool {
    (7..=40).contains(&word.len())
        && word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_lowercase())
}

/// A path word cut before anything that follows the path (`hosted.rs:missing_reason`), its commit kept.
fn path_of(word: &str) -> Option<&str> {
    let start = match word.split_once(':') {
        Some((sha, _)) if is_commit(sha) => sha.len() + 1,
        _ => 0,
    };
    let path = word[start..].split(':').next()?;
    let plain = path.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./-+@".contains(&b));
    (plain && (path.contains('/') || has_extension(path)) && !path.starts_with('-') && !path.ends_with('/'))
        .then(|| &word[..start + path.len()])
}

fn has_extension(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').is_some_and(|(stem, ext)| {
        stem.len() > 1
            && stem.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && (1..=5).contains(&ext.len())
            && ext.starts_with(|c: char| c.is_ascii_alphabetic())
    })
}

/// A path:line already present in the answer, stripped of trailing text that `SOURCE_LINE` rejects (`x.rs:12–20`).
fn clean_path_line(answer: &str) -> Option<String> {
    for word in words(answer) {
        let Some(path) = path_of(word) else { continue };
        let Some(after) = word[path.len()..].strip_prefix(':') else { continue };
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && after.as_bytes()[0] != b'0' {
            return Some(format!("{path}:{}", &after[..digits]));
        }
    }
    None
}

/// The word most surely a file: one with a directory and an extension, then an extension, then a directory. A sweep
/// command's own name is no source.
fn best_path(answer: &str) -> Option<&str> {
    let paths: Vec<&str> = words(answer).filter_map(path_of).filter(|path| *path != "tools/prior-art").collect();
    let ranked = |wanted: fn(&str) -> bool| paths.iter().copied().find(|path| wanted(path));
    ranked(|p| p.contains('/') && has_extension(p)).or_else(|| ranked(has_extension)).or_else(|| ranked(|_| true))
}

/// The answer with its source named first and the part it lacks left open.
fn open_source(answer: &str, source: &str, open: &str) -> String {
    match answer.strip_prefix(source) {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => format!("{source}{open}{rest}"),
        Some(rest) => format!("{source}{open} {rest}"),
        None => format!("{source}{open} | {answer}"),
    }
}

/// Matches `rules/class_brief.ts`'s `SOURCE_WORD` + `SOURCE_LINE` so `names_source` never claims a line passed when
/// `class_brief.ts` refused it.
fn is_source_word(raw: &str) -> bool {
    let w = raw.trim_start_matches('(');
    let rest = match w.split_once(':') {
        Some((head, tail))
            if (7..=40).contains(&head.len()) && head.bytes().all(|b| b.is_ascii_hexdigit()) && tail.contains(':') =>
        {
            tail
        }
        _ => w,
    };
    let Some((path, after)) = rest.split_once(':') else { return false };
    if path.is_empty() || path.bytes().any(|b| matches!(b, b':' | b'`' | b'<' | b'>')) {
        return false;
    }
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || after.as_bytes()[0] == b'0' {
        return false;
    }
    let tail = &after[digits..];
    let sentence_end = tail.strip_prefix(['.', ':']).is_some_and(|t| t.trim_matches([')', '\'', '"', ']']).is_empty());
    let column = tail.strip_prefix(':').is_some_and(|t| t.starts_with(|c: char| c.is_ascii_digit()));
    tail.is_empty() || tail.starts_with([')', ',', ';', '|', '\'', '"', ']', '-']) || sentence_end || column
}

fn first_source_word(answer: &str) -> Option<&str> {
    answer
        .split(|c: char| c.is_whitespace() || c == '`')
        .find(|w| is_source_word(w))
        .map(|w| w.trim_start_matches('('))
}

fn names_source(answer: &str) -> bool {
    first_source_word(answer).is_some()
}

/// Matches `rules/class_brief.ts`'s `EMPTY_SWEEP` + `SWEEP_PLACEHOLDER` + `field`.
fn answers_none_found(answer: &str) -> bool {
    let Some(rest) = answer
        .get(..10)
        .filter(|h| h.eq_ignore_ascii_case("none-found"))
        .map(|_| &answer[10..])
    else {
        return false;
    };
    let trimmed_ws = rest.trim_start_matches([' ', '\t']);
    let after = if let Some(after_sep) = trimmed_ws.strip_prefix([';', ',']) {
        after_sep.trim_start_matches([' ', '\t'])
    } else if rest.starts_with([' ', '\t']) {
        trimmed_ws
    } else {
        return false;
    };
    let cmd = after.trim().trim_matches(['`', '\'', '"']).trim();
    if cmd.is_empty() || cmd.starts_with('<') {
        return false;
    }
    let upper = cmd.to_ascii_uppercase();
    let is_placeholder = |p: &str| {
        upper.strip_prefix(p).is_some_and(|tail| {
            tail.is_empty() || !tail.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    };
    !(["TODO", "TBD", "NA", "N/A", "SEARCHED", "PENDING", "NOT-RUN", "NOT RUN", "NOT-SEARCHED", "NOT SEARCHED"]
        .into_iter()
        .any(is_placeholder)
        || cmd.starts_with("..")
        || cmd.starts_with('\u{2026}'))
}

fn find_commit(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'0'..=b'9' | b'a'..=b'f') {
            let prev_ok = i == 0
                || !matches!(
                    bytes[i - 1],
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'/' | b'-'
                );
            let start = i;
            while i < bytes.len() && matches!(bytes[i], b'0'..=b'9' | b'a'..=b'f') {
                i += 1;
            }
            let next_ok = i == bytes.len()
                || !matches!(bytes[i], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-');
            let cand = &text[start..i];
            if prev_ok && next_ok && is_commit(cand) {
                return Some(cand);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn has_history_search(text: &str) -> bool {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for (idx, tok) in tokens.iter().enumerate() {
        let clean = tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if !clean.eq_ignore_ascii_case("git") {
            continue;
        }
        let next = match tokens.get(idx + 1).copied() {
            Some("-C") => tokens.get(idx + 3).copied(),
            other => other,
        };
        if let Some(sub) = next {
            let sub_clean = sub.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            if sub_clean.eq_ignore_ascii_case("log") || sub_clean.eq_ignore_ascii_case("blame") {
                return true;
            }
        }
    }
    false
}

fn names_history(answer: &str) -> bool {
    find_commit(answer).is_some() || has_history_search(answer)
}

/// The three longest words of the brief's description, as a `--grep` alternation.
fn search_words(description: &str) -> String {
    let mut found: Vec<&str> = description
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .filter(|word| word.len() > 3)
        .collect();
    found.sort_by_key(|word| std::cmp::Reverse(word.len()));
    found.truncate(3);
    if found.is_empty() { "<symptom words>".to_owned() } else { found.join("|") }
}
