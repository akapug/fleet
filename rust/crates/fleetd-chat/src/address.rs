
/// Python's `str.isspace` (and so `\s` in a str pattern): Unicode whitespace plus the four ASCII separators —
/// the one copy is `fleetd_infra::shell::is_py_space`.
pub use fleetd_infra::shell::is_py_space as py_space;

/// Python's `\w` in a str pattern.
pub fn py_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub(crate) use fleetd_infra::chat_lead::scan_while;
pub use fleetd_infra::chat_lead::{declared_act, has_tag, lead_tokens, FYI_LEAD};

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
            let token = &t[i + 1..j];
            // `@scope/name@version` is a package, not a seat.
            let package = t.get(j) == Some(&'@') && token.contains(&'/');
            let multi_slash = token.iter().filter(|&&c| c == '/').count() > 1;
            if !package && !multi_slash && (j == t.len() || addressee_stop(t[j])) {
                out.push(token.iter().collect());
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

pub fn broadcast(text: &str, lead_only: bool, owner: bool) -> bool {
    let clean = strip_code_spans(text);
    if !broadcast_token(&clean) {
        return false;
    }
    !lead_only || owner || clean.split('\n').any(|line| broadcast_token(&line_lead(line).into_iter().collect::<String>()))
}

fn quote_span_end(t: &[char], i: usize) -> Option<usize> {
    let close = match t.get(i)? {
        '"' => '"',
        '`' => '`',
        '\u{201c}' => '\u{201d}',
        '\u{2018}' => '\u{2019}',
        _ => return None,
    };
    t[i + 1..].iter().position(|&c| c == close).map(|p| i + 2 + p)
}

/// needs_act.declared_fyi.
pub fn declared_fyi(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lead = lead_tokens(text);
    has_tag(&lead, "FYI") || text[lead.len()..].starts_with(FYI_LEAD)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeadTag {
    Act,
    Fyi,
}

enum LeadItem {
    Name(String),
    Tag(LeadTag),
}

fn tag_kind(body: &str) -> Option<LeadTag> {
    let bracketed = format!("[{body}]");
    if has_tag(&bracketed, "ACT") {
        Some(LeadTag::Act)
    } else if has_tag(&bracketed, "FYI") {
        Some(LeadTag::Fyi)
    } else {
        None
    }
}

fn parse_lead_items(lead: &str, out: &mut Vec<LeadItem>) {
    let t: Vec<char> = lead.chars().collect();
    let mut i = 0;
    while i < t.len() {
        if let Some(e) = quote_span_end(&t, i) {
            i = e;
        } else if t[i] == '@' {
            let j = scan_while(&t, i + 1, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
            if j > i + 1 {
                out.push(LeadItem::Name(t[i + 1..j].iter().collect()));
            }
            i = j.max(i + 1);
        } else if t[i] == '[' {
            if let Some(p) = t[i + 1..].iter().position(|&c| c == ']' || c == '\n') {
                if t[i + 1 + p] == ']' {
                    let body: String = t[i + 1..i + 1 + p].iter().collect();
                    if let Some(k) = tag_kind(&body) {
                        out.push(LeadItem::Tag(k));
                    }
                    i += p + 2;
                    continue;
                }
            }
            i += 1;
        } else {
            i += 1;
        }
    }
}

fn lead_span(text: &str) -> String {
    let t: Vec<char> = text.chars().collect();
    let mut i = 0;
    loop {
        let j = if t.get(i) == Some(&'@') {
            let e = scan_while(&t, i + 1, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
            if e == i + 1 {
                break;
            }
            e
        } else if t.get(i) == Some(&'[') && t.get(i + 1).is_some_and(char::is_ascii_alphabetic) {
            let e = scan_while(&t, i + 2, |c| c.is_ascii_alphanumeric() || py_space(c) || matches!(c, ';' | ':' | '.' | ',' | '/' | '-'));
            if t.get(e) != Some(&']') {
                break;
            }
            e + 1
        } else if t[i..].starts_with(&FYI_LEAD.chars().collect::<Vec<_>>()[..]) || t.get(i) == Some(&'(') {
            break;
        } else if let Some(e) = quote_span_end(&t, i) {
            e
        } else {
            // An ordinary word between lead items: carry on past it (and its spaces) to the next `@name`/`[TAG]`.
            let e = scan_while(&t, i, |c| !py_space(c) && !matches!(c, ',' | ':' | '.' | ';'));
            if e == i {
                break;
            }
            e
        };
        i = scan_while(&t, j, |c| py_space(c) || matches!(c, ',' | ':'));
        // A sentence end between lead items closes the lead: what follows is a new sentence, not the same lead.
        if t.get(i) == Some(&'.') || t.get(i) == Some(&';') {
            break;
        }
    }
    t[..i].iter().collect()
}

pub fn lead_act_fyi(text: &str) -> (Vec<String>, Vec<String>) {
    if text.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let lead = lead_span(text);
    let mut items = Vec::new();
    parse_lead_items(&lead, &mut items);
    if let Some(tail) = text[lead.len()..].strip_prefix(FYI_LEAD) {
        items.push(LeadItem::Tag(LeadTag::Fyi));
        parse_lead_items(&lead_tokens(tail), &mut items);
    }
    let first_tag = items.iter().position(|it| matches!(it, LeadItem::Tag(_)));
    let first_name = items.iter().position(|it| matches!(it, LeadItem::Name(_)));
    let (Some(ft), Some(fn_)) = (first_tag, first_name) else {
        return (Vec::new(), Vec::new());
    };
    let (mut act, mut fyi) = (Vec::new(), Vec::new());
    if ft < fn_ {
        // Prefix order: `[ACT] @a [FYI] @b @c` or `[FYI] [ACT] @a`.
        let mut active: Option<LeadTag> = None;
        let mut saw_name_since_tag = true;
        for item in items {
            match item {
                LeadItem::Tag(k) => {
                    active = match (active, saw_name_since_tag, k) {
                        (Some(LeadTag::Act), false, LeadTag::Fyi) => Some(LeadTag::Act),
                        _ => Some(k),
                    };
                    saw_name_since_tag = false;
                }
                LeadItem::Name(n) => {
                    saw_name_since_tag = true;
                    match active {
                        Some(LeadTag::Act) => act.push(n),
                        Some(LeadTag::Fyi) => fyi.push(n),
                        None => {}
                    }
                }
            }
        }
    } else {
        // Postfix order: `@a [ACT] @b @c [FYI]`, `@a [FYI] [ACT]`, or `@a [ACT] [FYI] @b`.
        let mut pending: Vec<String> = Vec::new();
        let mut last_fyi_len: usize = 0;
        let mut last_tag: Option<LeadTag> = None;
        for item in items {
            match item {
                LeadItem::Name(n) => {
                    if last_tag == Some(LeadTag::Act) {
                        last_tag = None;
                    }
                    last_fyi_len = 0;
                    pending.push(n);
                }
                LeadItem::Tag(k) => {
                    if !pending.is_empty() {
                        match k {
                            LeadTag::Act => {
                                act.append(&mut pending);
                                last_fyi_len = 0;
                            }
                            LeadTag::Fyi => {
                                last_fyi_len = pending.len();
                                fyi.append(&mut pending);
                            }
                        }
                        last_tag = Some(k);
                    } else if k == LeadTag::Act && last_fyi_len > 0 {
                        let start = fyi.len().saturating_sub(last_fyi_len);
                        act.extend(fyi.drain(start..));
                        last_fyi_len = 0;
                        last_tag = Some(k);
                    }
                }
            }
        }
        // A trailing run with no tag beside it is prose, not an addressee of the last tag.
        if !pending.is_empty() && last_tag == Some(LeadTag::Fyi) {
            fyi.append(&mut pending);
        }
    }
    (act, fyi)
}

/// Whether a lead token matches any name in `names` (same rule as `pending::names_seat`).
pub fn lead_names_match(tokens: &[String], names: &[String]) -> bool {
    tokens.iter().any(|t| {
        let trimmed = t.trim_end_matches('.');
        names.iter().any(|n| {
            crate::names::recipient_matches(trimmed, n)
                || t.to_lowercase().starts_with(&format!("{}/", n.to_lowercase()))
        })
    })
}

pub fn declared_fyi_for(text: &str, names: &[String]) -> bool {
    if declared_fyi(text) && !declared_act(text) {
        return true;
    }
    if !declared_fyi(text) {
        return false;
    }
    let (act, fyi) = lead_act_fyi(text);
    !fyi.is_empty() && lead_names_match(&fyi, names) && !lead_names_match(&act, names)
}

pub fn mentions(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let owned;
    let text = if text.contains('\u{60}') || text.contains("~~~") {
        owned = strip_code_spans(text);
        &owned
    } else {
        text
    };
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

/// Does `text` `@`-name any name in `names`: `mentions` over each, the one reader's answer for every one of them.
pub fn mentions_any(text: &str, names: &[String]) -> bool {
    !text.is_empty() && !names.is_empty() && names.iter().any(|n| mentions(text, n))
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
    fn the_address_grammar_parses_tokens_and_tags() {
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

    #[test]
    fn one_reader_of_an_at_mention() {
        let (dave, owner) = ("dave".to_string(), "owner-fixture".to_string());
        // An @ right after a name character names nobody: `x@dave` is an e-mail address.
        assert!(!mentions("x@dave please look", &dave));
        assert!(!mentions("me@owner-fixture", &owner));
        // An @-name in a code span names nobody; outside it the same name does.
        assert!(!mentions_any("run `@dave go`", std::slice::from_ref(&dave)));
        assert!(mentions("run `@dave go` and @dave too", &dave));
        // A full stop at the end of a sentence belongs to the sentence.
        assert!(mentions("thanks @dave.", &dave));
        assert!(mentions("tell @seat-b. now", "seat-b"), "a full stop ends a sentence, not a name");
        assert!(!mentions("tell @seat-b.keeper now", "seat-b"), "a dotted child is another name");
        // A child address SEAT/child names SEAT.
        assert!(mentions("@seat-b/child go", "seat-b"));
        // A whole name, in any case, and no longer name that happens to start with it.
        assert!(mentions("@owner-fixture please look", &owner));
        assert!(mentions("hi (@Owner-Fixture)", &owner));
        assert!(!mentions("@owner-fixtures", &owner));
        assert!(mentions("@seat-b go", "seat-b"));
        assert!(!mentions("@seat-b2 go", "seat-b"), "a longer name is another seat");
        assert!(!mentions("@seat-b-extra go", "seat-b"));
        assert!(!mentions("owner-fixture", &owner), "no @ at all names nobody");
        // `mentions_any` is the one reader over a list of names, and reads the text as typed.
        assert!(mentions_any("thanks @DAVE.", std::slice::from_ref(&dave)));
        assert!(!mentions_any("thanks nobody.", &[dave]));
    }

    #[test]
    fn a_two_slash_token_is_no_addressee() {
        // The case: a post quoting a model name reads no addressee, so no MALFORMED disclosure can fire.
        assert!(addressee_tokens("error says @cf/google/gemma-4-26b-a4b-it is unavailable").is_empty());
        assert!(addressee_tokens("@a/b/c/d @x/y/z/w").is_empty());
        // @seat, @seat/child and @all are kept, even beside the model name.
        assert_eq!(
            addressee_tokens("quoting @cf/google/gemma-4-26b-a4b-it, ask @dave, @seat/child and @all"),
            vec!["dave", "seat/child", "all"]
        );
        // A wrong name with one slash still reaches the door, which says MALFORMED or unknown.
        assert_eq!(addressee_tokens("@badseat/child go"), vec!["badseat/child"]);
        // A package `@scope/name@version` stays no addressee as before.
        assert!(addressee_tokens("run @scope/name@version please").is_empty());
    }
}
