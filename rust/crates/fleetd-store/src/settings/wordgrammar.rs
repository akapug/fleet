

use super::val::{self, Value};

/// CPython's default int-str digit limit (`sys.get_int_max_str_digits`).
pub const INT_STR_DIGITS: usize = 4300;

/// Grammar names a catalog entry's `word_grammar` may carry.
pub(crate) const GRAMMARS: [&str; 5] = ["capword", "family_lanes", "plan_lanes", "outward_allowed", "train_priority"];

const WORD_UNTIL: [&str; 2] = ["valid_until", "until"];

fn r(s: &str) -> String {
    val::repr_py(&Value::Str(s.to_string()))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= INT_STR_DIGITS && s.bytes().all(|c| c.is_ascii_digit())
}

fn name_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn slug_ok(s: &str) -> bool {
    (1..=160).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'/' | b'+' | b'-'))
}

fn premise_ok(val: &str) -> bool {
    let b = val.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn day_shaped(b: &[u8]) -> bool {
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9].iter().all(|&k| b[k].is_ascii_digit())
}

/// A strict `YYYY-MM-DD` day that exists and has a next day (`fleetd_infra::time::parse_date`; 9999-12-31 has none).
fn word_day_ok(value: &str) -> bool {
    fleetd_infra::time::parse_date(value).is_some_and(|day| day != (9999, 12, 31))
}

fn count_head(first: &str) -> Option<&str> {
    let b = first.as_bytes();
    let start = usize::from(b.first() == Some(&b'-'));
    let end = start + b[start..].iter().take_while(|c| c.is_ascii_digit()).count();
    (end > start).then(|| &first[..end])
}

fn read_capword_why(value: &str) -> Option<String> {
    let mut parts = value.split(':');
    let first = parts.next().unwrap_or("");
    let head = count_head(first);
    if head != Some(first) || head.is_some_and(|h| h.trim_start_matches('-').len() > INT_STR_DIGITS) {
        return Some(format!("the count {} does not read as a plain N", r(first)));
    }
    let mut seen: Vec<&str> = Vec::new();
    for clause in parts {
        let Some((raw, val_s)) = clause.split_once('=').filter(|(k, _)| {
            !seen.contains(if WORD_UNTIL.contains(k) { &WORD_UNTIL[0] } else { k })
        }) else {
            return Some(format!(
                "the clause {} is not one `key=value` of valid_until, until, premise",
                r(clause)
            ));
        };
        let key = if WORD_UNTIL.contains(&raw) { WORD_UNTIL[0] } else { raw };
        seen.push(key);
        if key == "premise" {
            if !premise_ok(val_s) {
                return Some(format!("the premise {} is no canonical store id", r(val_s)));
            }
        } else if !WORD_UNTIL.contains(&key) {
            return Some(format!("the clause {} is none of valid_until, until, premise", r(clause)));
        } else if !word_day_ok(val_s) {
            return Some(format!("the expiry {} is no YYYY-MM-DD calendar day", r(val_s)));
        }
    }
    None
}

fn form(grammar: &str) -> &'static str {
    match grammar {
        "capword" => "<seat-or-family>=<N>[:valid_until=YYYY-MM-DD][:premise=<store-id>]",
        "family_lanes" => "<family>=<N>[:split=<seat>/<w>+<seat>/<w>...][:basis=<slug>][:floor=<N>][:ceiling=<N>][:override=<who>][:valid_until=YYYY-MM-DD][:premise=<store-id>]",
        "outward_allowed" => "<owner>/<repo> | push:<owner>/<repo>[@<RFC3339>] | release:<owner>/<repo>#<tag>:commit=<40-hex>:sums=<64-hex>@<RFC3339> | public:<owner>/<repo>@<RFC3339>",
        "train_priority" => "<lane/... or 7-64 lowercase hex>@<zoned ISO instant> (e.g. lane/fix@2026-12-14T22:04Z)",
        _ => "<family>=<N>[:basis=<slug>]",
    }
}

fn capword_why(word: &str) -> Option<String> {
    match word.split_once('=') {
        Some((name, value)) if !name.is_empty() => read_capword_why(value),
        _ => Some("the word names no seat or family (`<name>=<N>`)".to_string()),
    }
}

fn family_lanes_why(word: &str) -> Option<String> {
    let Some((_, value)) = word.split_once('=').filter(|(f, _)| name_ok(f)) else {
        return Some("the word names no family (`<family>=<N>:split=...`)".to_string());
    };
    let mut parts = value.split(':');
    let head = parts.next().unwrap_or("");
    if !digits(head) {
        return Some(format!("the budget {} is no plain N of 0 or more", r(head)));
    }
    let (mut kept, mut seats): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    for clause in parts {
        let (key, val_s) = clause.split_once('=').unwrap_or((clause, ""));
        match key {
            "floor" | "ceiling" if !digits(val_s) => {
                return Some(format!("the {key} {} is no plain N of 0 or more", r(val_s)));
            }
            "override" | "basis" if !slug_ok(val_s) => {
                let tail = if key == "override" { " naming who set it" } else { "" };
                return Some(format!("the {key} {} is not one whitespace- and colon-free slug{tail}", r(val_s)));
            }
            "floor" | "ceiling" | "override" | "basis" => {}
            "split" => {
                for part in val_s.split('+') {
                    match part.split_once('/') {
                        Some((seat, w)) if name_ok(seat) && digits(w) => seats.push(seat),
                        _ => return Some(format!("the split part {} is not <seat>/<weight>", r(part))),
                    }
                }
            }
            "premise" | "valid_until" | "until" => kept.push(clause),
            _ => {
                return Some(format!(
                    "the clause {} is none of split, basis, floor, ceiling, override, valid_until, premise",
                    r(clause)
                ));
            }
        }
    }
    if seats.iter().enumerate().any(|(i, s)| seats[..i].contains(s)) {
        return Some("the split names a seat twice".to_string());
    }
    let tail = std::iter::once("0").chain(kept).collect::<Vec<_>>().join(":");
    read_capword_why(&tail)
}

fn plan_lanes_why(word: &str) -> Option<String> {
    match word.split_once('=') {
        Some((name, value)) if !name.trim().is_empty() => {
            let head = value.split(':').next().unwrap_or("");
            (!digits(head)).then(|| format!("the count {} is no plain N of 0 or more", r(head)))
        }
        _ => Some("the word names no family (`<family>=<N>[:basis=<slug>]`)".to_string()),
    }
}

fn repo_part_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn repo_slug_ok(s: &str) -> bool {
    s.split_once('/')
        .is_some_and(|(o, r)| !r.contains('/') && repo_part_ok(o) && repo_part_ok(r))
}

fn tag_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.contains("..")
        && s.chars().all(|c| {
            !c.is_whitespace() && !c.is_control() && !matches!(c, '#' | '@' | ':' | '\\')
        })
}

fn lower_hex_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn rfc3339_with_offset_ok(val: &str) -> bool {
    fleetd_infra::time::UtcTimestamp::parse_rfc3339(val).is_some()
}

fn outward_allowed_why(word: &str) -> Option<String> {
    let Some((act, rest)) = word.split_once(':') else {
        if word.contains('#') || word.contains('@') || !repo_slug_ok(word) {
            return Some(format!(
                "the legacy entry {} is not one bare owner/repo slug",
                r(word)
            ));
        }
        return None;
    };
    match act {
        "push" => {
            if rest.contains('#') {
                return Some(format!("push entry {} takes no #tag", r(word)));
            }
            match rest.split_once('@') {
                None => {
                    if !repo_slug_ok(rest) {
                        return Some(format!("the repository {} is not one owner/repo slug", r(rest)));
                    }
                    None
                }
                Some((slug, end)) => {
                    if !repo_slug_ok(slug) {
                        return Some(format!("the repository {} is not one owner/repo slug", r(slug)));
                    }
                    if !rfc3339_with_offset_ok(end) {
                        return Some(format!(
                            "the end {} is not an RFC3339 timestamp with offset (e.g. 2026-12-30T13:00:00Z)",
                            r(end)
                        ));
                    }
                    None
                }
            }
        }
        "public" => {
            if rest.contains('#') {
                return Some(format!("public entry {} takes no #tag", r(word)));
            }
            let Some((slug, end)) = rest.split_once('@') else {
                return Some(format!(
                    "public entry {} is missing its mandatory @RFC3339 end with offset",
                    r(word)
                ));
            };
            if !repo_slug_ok(slug) {
                return Some(format!("the repository {} is not one owner/repo slug", r(slug)));
            }
            if !rfc3339_with_offset_ok(end) {
                return Some(format!(
                    "the end {} is not an RFC3339 timestamp with offset (e.g. 2026-12-30T13:00:00Z)",
                    r(end)
                ));
            }
            None
        }
        "release" => {
            let Some((body, end)) = rest.split_once('@') else {
                return Some(format!(
                    "release entry {} is missing its mandatory @RFC3339 end with offset",
                    r(word)
                ));
            };
            let Some((slug, after_hash)) = body.split_once('#') else {
                return Some(format!(
                    "release entry {} is missing its mandatory #TAG",
                    r(word)
                ));
            };
            if !repo_slug_ok(slug) {
                return Some(format!("the repository {} is not one owner/repo slug", r(slug)));
            }
            let parts: Vec<&str> = after_hash.split(':').collect();
            if parts.len() != 3 {
                return Some(format!(
                    "release entry {} must carry #TAG:commit=<40-hex>:sums=<64-hex>@<RFC3339>",
                    r(word)
                ));
            }
            let (tag, commit_clause, sums_clause) = (parts[0], parts[1], parts[2]);
            if !tag_ok(tag) {
                return Some(format!("the release tag {} is invalid", r(tag)));
            }
            let Some(commit) = commit_clause.strip_prefix("commit=") else {
                return Some(format!(
                    "release entry {} is missing mandatory :commit=<40-hex>",
                    r(word)
                ));
            };
            if !lower_hex_len(commit, 40) {
                return Some(format!(
                    "the release commit {} is not 40 lowercase hex chars",
                    r(commit)
                ));
            }
            let Some(sums) = sums_clause.strip_prefix("sums=") else {
                return Some(format!(
                    "release entry {} is missing mandatory :sums=<64-hex>",
                    r(word)
                ));
            };
            if !lower_hex_len(sums, 64) {
                return Some(format!(
                    "the release sums {} is not 64 lowercase hex chars",
                    r(sums)
                ));
            }
            if !rfc3339_with_offset_ok(end) {
                return Some(format!(
                    "the end {} is not an RFC3339 timestamp with offset (e.g. 2026-12-30T13:00:00Z)",
                    r(end)
                ));
            }
            None
        }
        _ => Some(format!(
            "the outward act {} is none of push, release, public",
            r(act)
        )),
    }
}

/// scripts/land lead_entries: minute precision or seconds, with a mandatory zone.
/// Keep its whole-second precision; expiry is the reader's decision, not a write error.
/// Reject invalid offsets even though the reader would do arithmetic on them.
fn train_instant_ok(when: &str) -> bool {
    let Some((day, time)) = when.split_once('T') else { return false };
    let Some(at) = time.find(['Z', 'z', '+', '-']) else { return false };
    let (clock, zone) = time.split_at(at);
    let clock = match clock.split_once('.') {
        Some((hms, frac)) if hms.len() == 8 && !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) => hms,
        Some(_) => return false,
        None => clock,
    };
    let seconds = if clock.len() == 5 { ":00" } else { "" };
    let mut zone = zone.to_owned();
    if zone.len() == 5 && zone.is_ascii() { // ±HHMM → ±HH:MM
        zone.insert(3, ':');
    }
    rfc3339_with_offset_ok(&format!("{day}T{clock}{seconds}{zone}"))
}

fn train_priority_why(entry: &str) -> Option<String> {
    let compact = entry.replace([' ', '\t', '\r', '\n'], "");
    let (word, when) = compact.split_once('@').unwrap_or((&compact, ""));
    let lane = word.strip_prefix("lane/").is_some_and(|name| {
        name.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
    });
    let tip = (7..=64).contains(&word.len()) && word.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !lane && !tip {
        return Some("names no lane or tip".into());
    }
    (!train_instant_ok(when)).then(|| "names no instant with its zone".into())
}

pub fn word_error(grammar: &str, word: &str) -> Option<String> {
    match grammar {
        "capword" => capword_why(word),
        "family_lanes" => family_lanes_why(word),
        "outward_allowed" => outward_allowed_why(word),
        "train_priority" => train_priority_why(word),
        _ => plan_lanes_why(word),
    }
}

fn instant_end(b: &[u8], at: usize) -> Option<usize> {
    let two = |i: usize| i + 2 <= b.len() && b[i].is_ascii_digit() && b[i + 1].is_ascii_digit();
    if !(at < b.len() && b[at] == b'T' && two(at + 1)) {
        return None;
    }
    let mut mins = [at + 3, 0, 0];
    let mut n_mins = 1;
    while n_mins < 3 {
        let last = mins[n_mins - 1];
        if last < b.len() && b[last] == b':' && two(last + 1) {
            mins[n_mins] = last + 3;
            n_mins += 1;
        } else {
            break;
        }
    }
    let ends_ok = |i: usize| i == b.len() || b[i] == b':';
    for &m in mins[..n_mins].iter().rev() {
        let frac = (m < b.len() && b[m] == b'.')
            .then(|| b[m + 1..].iter().take_while(|c| c.is_ascii_digit()).count())
            .filter(|&n| n > 0)
            .map(|n| m + 1 + n);
        for f in frac.into_iter().chain(std::iter::once(m)) {
            let z = if f < b.len() && b[f] == b'Z' {
                [Some(f + 1), None, None, Some(f)]
            } else if f < b.len() && matches!(b[f], b'+' | b'-') && two(f + 1) {
                let h = f + 3;
                [
                    (h < b.len() && b[h] == b':' && two(h + 1)).then_some(h + 3),
                    two(h).then_some(h + 2),
                    Some(h),
                    Some(f),
                ]
            } else {
                [Some(f), None, None, None]
            };
            if let Some(end) = z.into_iter().flatten().find(|&i| ends_ok(i)) {
                return Some(end);
            }
        }
    }
    None
}

fn as_day(word: &str) -> Option<String> {
    let b = word.as_bytes();
    let (mut out, mut i, mut changed) = (String::new(), 0usize, false);
    while i < b.len() {
        if i == 0 || b[i - 1] == b':' {
            for head in ["valid_until=", "until="] {
                let day_at = i + head.len();
                if let Some(end) = (word[i..].starts_with(head)
                    && day_at + 10 <= b.len()
                    && day_shaped(&b[day_at..day_at + 10]))
                    .then(|| instant_end(b, day_at + 10))
                    .flatten()
                {
                    out.push_str(head);
                    out.push_str(&word[day_at..day_at + 10]);
                    i = end;
                    changed = true;
                    break;
                }
            }
        }
        if i >= b.len() {
            break;
        }
        let ch = word[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    changed.then_some(out)
}

pub fn refused_word(grammar: &str, word: &str) -> Option<String> {
    let why = word_error(grammar, word)?;
    let mut said = format!("{}: {why}; accepted: {}", r(word), form(grammar));
    if let Some(fixed) = as_day(word).filter(|f| word_error(grammar, f).is_none()) {
        said.push_str(&format!(
            "; as a day it reads: {fixed} (an instant rides --until <ISO instant>, which reverts the whole value)"
        ));
    }
    Some(said)
}

pub fn refusal(key: &str, entry: Option<&Value>, old: &Value, new: &Value) -> Option<String> {
    let grammar = entry?.get("word_grammar")?.as_str()?;
    let Value::Array(items) = new else { return None };
    let texts = |v: Option<&Value>| -> Vec<String> {
        match v {
            Some(Value::Array(xs)) => xs.iter().map(val::str_py).collect(),
            _ => Vec::new(),
        }
    };
    // The train reads the replacement as an ordered list. A previously ignored
    // entry must not survive as the only priority when a valid word is removed.
    let standing = if grammar == "train_priority" { Vec::new() } else { texts(Some(old)) };
    let sentinels = texts(entry.and_then(|e| e.get("default")));
    let bad: Vec<String> = items
        .iter()
        .map(val::str_py)
        .filter(|w| !standing.contains(w) && !sentinels.contains(w))
        .filter_map(|w| refused_word(grammar, &w))
        .collect();
    if bad.is_empty() {
        return None;
    }
    let noun = if bad.len() == 1 { "this word" } else { "these words" };
    Some(format!("{key}'s reader would read {noun} malformed: {}", bad.join("; ")))
}
