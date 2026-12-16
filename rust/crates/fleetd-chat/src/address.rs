//! Who a row addresses (gen3 fleetd/chatread/address.py, classify.py's lead grammar, needs_act.py's FYI tag): code spans
//! masked, the addressee tokens a post records, the address lead a broadcast and a refusal read, and the typed lead tags.
//! Each pattern is gen3's regex walked by hand (DECISIONS.md in the plan home: no regex crate), on code points as Python indexes them.

/// Python's `str.isspace` (and so `\s` in a str pattern): Unicode whitespace plus the four ASCII separators.
pub fn py_space(c: char) -> bool {
    crate::meld::block::is_py_space(c)
}

/// Python's `\w` in a str pattern.
pub fn py_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub(crate) fn scan_while(t: &[char], mut i: usize, pred: impl Fn(char) -> bool) -> usize {
    while i < t.len() && pred(t[i]) {
        i += 1;
    }
    i
}

fn scan_indent(t: &[char], i: usize) -> usize {
    scan_while(&t[..t.len().min(i + 3)], i, |c| matches!(c, ' ' | '\t'))
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

fn mask(chars: &[char]) -> impl Iterator<Item = char> + '_ {
    chars.iter().map(|&c| if c == '\n' { '\n' } else { ' ' })
}

/// `_FENCE_OPEN` at `i`: (marker char, marker length, end of the info string), for `[ \t]{0,3}(`{3,}|~{3,})([^\n]*)`.
fn fence_open(t: &[char], i: usize) -> Option<(char, usize, usize, usize)> {
    let j = scan_indent(t, i);
    let mark = *t.get(j)?;
    if mark != '\u{60}' && mark != '~' {
        return None;
    }
    let info = scan_while(t, j, |c| c == mark);
    let len = info - j;
    (len >= 3).then(|| (mark, len, info, scan_while(t, info, |c| c != '\n')))
}

/// The fence's close, searched from `from` (`^[ \t]{0,3}M{len,}[ \t]*\r?$` under re.M): the end of the match.
fn fence_close(t: &[char], from: usize, mark: char, len: usize) -> Option<usize> {
    let mut line = from;
    while line <= t.len() {
        if line == from || (line > 0 && t[line - 1] == '\n') {
            let run = scan_indent(t, line);
            let after_mark = scan_while(t, run, |c| c == mark);
            if after_mark - run >= len {
                let mut j = scan_while(t, after_mark, |c| matches!(c, ' ' | '\t'));
                if t.get(j) == Some(&'\r') {
                    j += 1;
                }
                if j == t.len() || t[j] == '\n' {
                    return Some(j);
                }
            }
        }
        line += t[line..].iter().position(|&c| c == '\n')? + 1;
    }
    None
}

/// `strip_code_spans`: fenced blocks and inline backtick spans become spaces, newlines and indices kept.
pub fn strip_code_spans(text: &str) -> String {
    if !text.contains('\u{60}') && !text.contains("~~~") {
        return text.to_string();
    }
    let t: Vec<char> = text.chars().collect();
    let (n, mut out, mut i) = (t.len(), String::with_capacity(text.len()), 0);
    while i < n {
        if i == 0 || t[i - 1] == '\n' {
            if let Some((mark, len, info, eol)) = fence_open(&t, i) {
                if mark != '\u{60}' || !t[info..eol].contains(&'\u{60}') {
                    let line_end = eol + usize::from(t.get(eol) == Some(&'\n'));
                    let end = fence_close(&t, line_end, mark, len)
                        .map_or(n, |e| e + usize::from(t.get(e) == Some(&'\n')));
                    out.extend(mask(&t[i..end]));
                    i = end;
                    continue;
                }
            }
        }
        if t[i] == '\u{60}' {
            let j = scan_while(&t, i, |c| c == '\u{60}');
            let (run, para_end) = (j - i, blank_line(&t, j).unwrap_or(n));
            let (mut matched, mut k) = (None, j);
            while let Some(p) = t[k..para_end].iter().position(|&c| c == '\u{60}') {
                let pos = k + p;
                let e = scan_while(&t[..para_end], pos, |c| c == '\u{60}');
                if e - pos == run {
                    matched = Some(e);
                    break;
                }
                k = e;
            }
            if let Some(e) = matched {
                out.extend(mask(&t[i..e]));
                i = e;
            } else {
                out.extend(&t[i..j]);
                i = j;
            }
            continue;
        }
        match t[i..].iter().position(|&c| c == '\n' || c == '\u{60}') {
            None => {
                out.extend(&t[i..]);
                break;
            }
            Some(p) => {
                let end = i + p + usize::from(t[i + p] == '\n');
                out.extend(&t[i..end]);
                i = end;
            }
        }
    }
    out
}

/// `_BLANK_LINE` (`\n[ \t]*\n`) searched from `from`: where it starts.
fn blank_line(t: &[char], from: usize) -> Option<usize> {
    (from..t.len()).find(|&i| t[i] == '\n' && t.get(scan_while(t, i + 1, |c| matches!(c, ' ' | '\t'))) == Some(&'\n'))
}

fn addressee_stop(c: char) -> bool {
    py_space(c) || "@,;:!?()[]{}<>\"'".contains(c)
}

/// `_ADDRESSEE.finditer` over `text` (already stripped of code): each addressee token, `@` not included.
pub fn addressee_tokens(text: &str) -> Vec<String> {
    let t: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < t.len() {
        if t[i] == '@'
            && (i == 0 || !(name_char(t[i - 1]) || t[i - 1] == '/' || t[i - 1] == '\u{60}'))
            && t.get(i + 1).is_some_and(char::is_ascii_alphanumeric)
        {
            let j = scan_while(&t, i + 1, |c| !addressee_stop(c) && c != '\u{60}');
            if j == t.len() || addressee_stop(t[j]) {
                out.push(t[i + 1..j].iter().collect());
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

const BROADCAST: [&str; 3] = ["all", "fleet", "everyone"];

/// `_BROADCAST.search`: an `@all`, `@fleet` or `@everyone` (any case) with no name character either side.
pub fn broadcast_token(text: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let edge = |c: char| name_char(c) || c == '\u{60}';
    (0..t.len()).any(|i| {
        t[i] == '@'
            && (i == 0 || !edge(t[i - 1]))
            && BROADCAST.iter().any(|w| {
                let n = w.chars().count();
                i + 1 + n <= t.len()
                    && t[i + 1..i + 1 + n].iter().collect::<String>().to_lowercase() == *w
                    && t.get(i + 1 + n).is_none_or(|&c| !edge(c))
            })
    })
}

/// `_BROADCAST.fullmatch`.
pub fn is_broadcast(word: &str) -> bool {
    word.strip_prefix('@').is_some_and(|w| BROADCAST.contains(&w.to_lowercase().as_str()))
}

/// `_LEAD_DECOR.match(line).end()`.
fn lead_decor(t: &[char]) -> usize {
    t.iter()
        .position(|&c| py_word(c) || "@[\"'\u{60}<>(\u{201c}\u{201d}\u{2018}\u{2019}\n".contains(c))
        .unwrap_or(t.len())
}

/// `_LEAD_RUN.match(line, at)`: the run's end.
fn lead_run(t: &[char], at: usize) -> usize {
    let mut i = at;
    loop {
        if t.get(i) == Some(&'@') {
            let j = scan_while(t, i + 1, name_char);
            if j == i + 1 {
                return i;
            }
            i = j;
        } else if t.get(i) == Some(&'[') {
            let Some(p) = t[i + 1..].iter().position(|&c| c == ']' || c == '\n' || c == '@') else { return i };
            let body = &t[i + 1..i + 1 + p];
            if t[i + 1 + p] != ']' || body.is_empty() || body.len() > 80 || !body.iter().any(|&c| py_word(c) && !c.is_numeric() && c != '_') {
                return i;
            }
            i += p + 2;
        } else {
            return i;
        }
        i = scan_while(t, i, |c| " \t,:;/|\u{2013}\u{2014}-".contains(c));
    }
}

fn line_lead(line: &str) -> Vec<char> {
    let t: Vec<char> = line.chars().collect();
    let at = lead_decor(&t);
    t[at..lead_run(&t, at)].to_vec()
}

/// `addressed_tokens`: the @tokens in each line's address lead, outside code.
pub fn addressed_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in strip_code_spans(text).split('\n') {
        let run = line_lead(line);
        let mut i = 0;
        while i < run.len() {
            if run[i] == '@' {
                let j = scan_while(&run, i + 1, name_char);
                if j > i + 1 {
                    out.push(run[i + 1..j].iter().collect());
                }
                i = j;
            } else {
                i += 1;
            }
        }
    }
    out
}

/// `broadcast(row)` with `wake.broadcast_lead_only` (gen3's default on): a broadcast token in a line's address lead. The
/// owner's own rail row (`machine.owner_rail`) keeps the token-anywhere reading; `owner` says whether this row is one.
pub fn broadcast(text: &str, lead_only: bool, owner: bool) -> bool {
    let clean = strip_code_spans(text);
    if !broadcast_token(&clean) {
        return false;
    }
    !lead_only || owner || clean.split('\n').any(|line| broadcast_token(&line_lead(line).into_iter().collect::<String>()))
}

/// classify.py `_LEAD_TOKENS.match(text).group(0)`: leading @mentions and [TAG]s with their separators.
pub fn lead_tokens(text: &str) -> String {
    let t: Vec<char> = text.chars().collect();
    t[..crate::tags::lead_end(&t)].iter().collect()
}

/// A tag's opening bracket (a chat tag, not JSON).
const OPEN: char = '[';

/// `_FYI_TAG` / `_ACT_TAG` searched in `lead`: `[NAME]` or `[NAME<sep>...]`, any case.
pub fn has_tag(lead: &str, name: &str) -> bool {
    let (t, n): (Vec<char>, usize) = (lead.chars().collect(), name.chars().count());
    (0..t.len()).any(|i| {
        if t[i] != OPEN || i + 1 + n > t.len() || !t[i + 1..i + 1 + n].iter().zip(name.chars()).all(|(a, b)| a.eq_ignore_ascii_case(&b)) {
            return false;
        }
        match t.get(i + 1 + n) {
            Some(']') => true,
            Some(&c) if py_space(c) || ";:,/".contains(c) => t[i + 2 + n..].contains(&']'),
            _ => false,
        }
    })
}

/// classify.py FYI_LEAD.
pub const FYI_LEAD: &str = "FYI, nothing to do: ";

/// needs_act.declared_fyi.
pub fn declared_fyi(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lead = lead_tokens(text);
    has_tag(&lead, "FYI") || text[lead.len()..].starts_with(FYI_LEAD)
}

/// classify.declared_act.
pub fn declared_act(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lead = lead_tokens(text);
    has_tag(&lead, "ACT") || text[lead.len()..].strip_prefix(FYI_LEAD).is_some_and(|tail| has_tag(&lead_tokens(tail), "ACT"))
}

/// `_mention_re(name).search(text)`: `@name` in any case (with a `/label` child suffix when the name has none), with no name
/// character before the `@` (`[A-Za-z0-9._\`-]`) and none after (`[A-Za-z0-9_/\`-]`, or a `.` that goes on into one).
pub fn mentions(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let (t, n): (Vec<char>, Vec<char>) = (text.chars().collect(), name.chars().collect());
    let edge = |c: char| c.is_ascii_alphanumeric() || "._\u{60}-".contains(c);
    let clear = |e: usize| match t.get(e) {
        None => true,
        Some(&c) if c.is_ascii_alphanumeric() || "_/\u{60}-".contains(c) => false,
        Some('.') => !t.get(e + 1).is_some_and(|&c| c.is_ascii_alphanumeric() || "_\u{60}-".contains(c)),
        _ => true,
    };
    let child = !name.contains('/');
    (0..t.len()).any(|i| {
        if t[i] != '@' || (i > 0 && edge(t[i - 1])) {
            return false;
        }
        let after = i + 1 + n.len();
        if t.len() < after || !t[i + 1..after].iter().zip(&n).all(|(a, b)| a.to_lowercase().eq(b.to_lowercase())) {
            return false;
        }
        let child_end = (child && t.get(after) == Some(&'/') && t.get(after + 1).is_some_and(char::is_ascii_alphanumeric))
            .then(|| scan_while(&t, after + 2, |c| c.is_ascii_alphanumeric() || "._-".contains(c)));
        child_end.is_some_and(|end| (after + 2..=end).rev().any(clear)) || clear(after)
    })
}

/// `mentions_any`: does `text` address any name in `names` outside code spans and blocks?
pub fn mentions_any(text: &str, names: &[String]) -> bool {
    if text.is_empty() || names.is_empty() {
        return false;
    }
    let clean = strip_code_spans(text);
    names.iter().any(|n| mentions(&clean, n))
}

/// address.split: a child address `seat/label`, or None.
pub fn split(address: &str) -> Option<(String, String)> {
    let (seat, name) = address.split_once('/')?;
    if name.contains('/') || !crate::names::is_seat_token(seat) || name.is_empty() || !name.chars().all(name_char) {
        return None;
    }
    let trimmed = name.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    (trimmed == name).then(|| (seat.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_grammar_reads_as_gen3s() {
        assert_eq!(addressee_tokens("@seat-b please, @all and x@y @-no"), vec!["seat-b", "all"]);
        assert_eq!(addressee_tokens("@ok. @bad`"), vec!["ok."]);
        assert_eq!(strip_code_spans("a `@x` b"), "a      b");
        assert_eq!(addressed_tokens("- @a @b: hi @c\n[ACT] @d go"), vec!["a", "b", "d"]);
        assert!(broadcast("@all heads up", true, false));
        assert!(!broadcast("talks about @all here", true, false));
        assert_eq!(lead_tokens("@a [FYI; x] hi"), "@a [FYI; x] ");
        assert!(declared_fyi("@a [FYI] hi") && !declared_fyi("[FYIX] hi") && declared_act("[ACT] do"));
        assert_eq!(split("seat/label"), Some(("seat".into(), "label".into())));
        assert_eq!(split("seat/a/b"), None);
    }
}
