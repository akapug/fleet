//! The same test command without the filter that cut the failure's message: `cargo test | grep FAILED` is `cargo test`.

const FILTERS: [&str; 9] = ["tail", "head", "grep", "egrep", "rg", "sed", "awk", "cut", "wc"];
const RUNNERS: [&str; 6] = ["cargo test", "cargo nextest", "go test", "pytest", "vitest", "test-workspace"];
// `fab test -- bash -c '...'` in a wrapper's own `bash -c`: the depth the runner is read to.
const MAX_NESTING: usize = 2;

/// The command with every filter dropped from the pipelines that run tests, and the first filter it had. `None` when it
/// has none, or its quoting is not one this reader can keep whole.
pub(crate) fn unfiltered(command: &str) -> Option<(String, String)> {
    let mut first = None;
    let whole = strip(command, MAX_NESTING, &mut first)?;
    Some((new_job(&whole), first?))
}

// A key names one job for good: the same key would answer with the filtered run again.
fn new_job(command: &str) -> String {
    let Some(at) = command.find(" --key ").filter(|&at| command[..at].contains("fab ")) else { return command.to_owned() };
    let rest = command[at + " --key ".len()..].trim_start();
    format!("{}{}", &command[..at], rest.find(' ').map_or("", |end| &rest[end..]))
}

struct Piece<'a> {
    text: &'a str,
    /// The operator before it: `|` joins it to the piece before.
    piped: bool,
    /// Where its operator starts, so a dropped piece takes it along.
    from: usize,
    to: usize,
}

fn strip(command: &str, nesting: usize, first: &mut Option<String>) -> Option<String> {
    let (mut out, mut tests) = (String::with_capacity(command.len()), false);
    for piece in pieces(command)? {
        if !piece.piped {
            tests = RUNNERS.iter().any(|r| piece.text.contains(r));
        }
        let program = piece.text.split_whitespace().next().and_then(|w| w.rsplit('/').next()).unwrap_or("");
        if tests && piece.piped && FILTERS.contains(&program) {
            first.get_or_insert_with(|| format!("| {}", piece.text.trim()));
            out.truncate(out.trim_end().len());
            continue;
        }
        out.push_str(&command[piece.from..piece.to - piece.text.len()]);
        out.push_str(&if tests { scripts(piece.text, nesting, first)? } else { piece.text.to_owned() });
    }
    Some(out)
}

// One piece of a test pipeline: the scripts it quotes after `-c`, and its output thrown away.
fn scripts(piece: &str, nesting: usize, first: &mut Option<String>) -> Option<String> {
    let mut out = String::with_capacity(piece.len());
    let mut rest = piece;
    while let Some(at) = rest.find(['\'', '"']) {
        let quote = if rest.as_bytes()[at] == b'\'' { '\'' } else { '"' };
        let end = at + 1 + closing(&rest[at + 1..], quote)?;
        let (before, script) = (&rest[..at], &rest[at + 1..end]);
        out.push_str(&loud(before, first));
        out.push(quote);
        let runs = before.trim_end().rsplit(' ').next().is_some_and(|w| w.starts_with('-') && w.ends_with('c'));
        match nesting.checked_sub(1).filter(|_| runs && (quote == '\'' || !script.contains('\\'))) {
            Some(nesting) => out.push_str(&strip(script, nesting, first)?),
            None => out.push_str(script),
        }
        out.push(quote);
        rest = &rest[end + 1..];
    }
    out.push_str(&loud(rest, first));
    Some(out)
}

// Unquoted words without a `>/dev/null` on the output (not on the errors alone).
fn loud(words: &str, first: &mut Option<String>) -> String {
    let mut out = words.to_owned();
    for quiet in [" &>/dev/null", " &> /dev/null", " 1>/dev/null", " >/dev/null", " > /dev/null"] {
        if let Some(at) = out.find(quiet) {
            out.replace_range(at..at + quiet.len(), "");
            first.get_or_insert_with(|| quiet.trim().to_owned());
        }
    }
    out
}

// The length up to the quote that closes one just opened.
fn closing(text: &str, quote: char) -> Option<usize> {
    let mut escaped = false;
    text.char_indices().find_map(|(at, c)| {
        let ends = c == quote && !escaped;
        escaped = c == '\\' && quote == '"' && !escaped;
        ends.then_some(at)
    })
}

// The simple commands of a line, split at its unquoted operators.
fn pieces(command: &str) -> Option<Vec<Piece<'_>>> {
    let bytes = command.as_bytes();
    let (mut out, mut from, mut start, mut piped, mut at) = (Vec::new(), 0, 0, false, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            q @ (b'\'' | b'"') => at += 2 + closing(&command[at + 1..], char::from(q))?,
            // `2>&1` and `&>file` are words, not operators.
            b'&' if at > 0 && bytes[at - 1] == b'>' || bytes.get(at + 1) == Some(&b'>') => at += 1,
            b @ (b'|' | b'&' | b';' | b'\n' | b'(' | b')') => {
                out.push(Piece { text: &command[start..at], piped, from, to: at });
                from = at;
                let next = bytes.get(at + 1).copied();
                piped = b == b'|' && next != Some(b'|');
                at += if matches!((b, next), (b'|', Some(b'|' | b'&')) | (b'&', Some(b'&'))) { 2 } else { 1 };
                start = at;
            }
            _ => at += 1,
        }
    }
    out.push(Piece { text: command.get(start..)?, piped, from, to: command.len() });
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::unfiltered;

    #[test]
    fn the_same_command_without_its_filter() {
        for (filtered, whole, first) in [
            ("cargo test -p x 2>&1 | tail -30", "cargo test -p x 2>&1", "| tail -30"),
            ("cargo test > /dev/null; echo $?", "cargo test; echo $?", "> /dev/null"),
            (
                r#"fab test --key k1 --repo /w -- bash -c 'cd rust && cargo test -p x 2>&1 | grep -E "panicked|FAILED" | head -5; exit ${PIPESTATUS[0]}' | tail"#,
                r#"fab test --repo /w -- bash -c 'cd rust && cargo test -p x 2>&1; exit ${PIPESTATUS[0]}'"#,
                r#"| grep -E "panicked|FAILED""#,
            ),
            ("ls | head; (cd web && npx vitest run | grep FAIL) || exit 1", "ls | head; (cd web && npx vitest run) || exit 1", "| grep FAIL"),
            ("go test ./... | tee o.txt | tail -3", "go test ./... | tee o.txt", "| tail -3"),
        ] {
            let (text, cut) = unfiltered(filtered).unwrap_or_else(|| panic!("{filtered}"));
            assert_eq!((text.as_str(), cut.as_str()), (whole, first), "{filtered}");
        }
        // No filter, none on the test run, errors alone thrown away, or quoting left open.
        for kept in ["cargo test", "ls | tail; cargo test", "cargo test 2>/dev/null", "cargo test 'a | tail", "git log | grep fix"] {
            assert_eq!(unfiltered(kept), None, "{kept}");
        }
    }
}
