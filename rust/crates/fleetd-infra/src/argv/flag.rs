//! gen3's flag check (fleetd/argv.py unknown_flag, unknown_flag_refusal, suggest): a verb refuses a long flag it does not
//! read, before it acts, naming the nearest real one. One copy for every duty (DECISIONS 12-03 5:25am PT).

/// difflib.SequenceMatcher(None, a, b).ratio() with no junk (a seat name is far below autojunk's 200).
pub fn ratio(a: &[char], b: &[char]) -> f64 {
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    let mut b2j: std::collections::BTreeMap<char, Vec<usize>> = std::collections::BTreeMap::new();
    for (j, &c) in b.iter().enumerate() {
        b2j.entry(c).or_default().push(j);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut bi, mut bj, mut size) = (alo, blo, 0usize);
        let mut j2len: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
        for (i, c) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut next = std::collections::BTreeMap::new();
            for &j in b2j.get(c).map(Vec::as_slice).unwrap_or(&[]) {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|p| j2len.get(&p)).copied().unwrap_or(0) + 1;
                next.insert(j, k);
                if k > size {
                    (bi, bj, size) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = next;
        }
        (bi, bj, size)
    };
    let mut matched = 0;
    let mut queue = vec![(0, a.len(), 0, b.len())];
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            matched += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    2.0 * matched as f64 / total as f64
}

/// difflib.get_close_matches(word, candidates, n=1, cutoff): the best ratio at or above the cutoff, ties to the greater.
pub fn close_match<S: AsRef<str>>(word: &str, candidates: &[S], cutoff: f64) -> Option<String> {
    let w: Vec<char> = word.chars().collect();
    let mut best: Option<(f64, &str)> = None;
    for x in candidates.iter().map(AsRef::as_ref) {
        let c: Vec<char> = x.chars().collect();
        let score = ratio(&c, &w);
        if score >= cutoff && best.is_none_or(|(s, b)| score > s || (score == s && x > b)) {
            best = Some((score, x));
        }
    }
    best.map(|(_, x)| x.to_string())
}

/// gen3 fleetd/argv.py suggest (n=1): the nearest candidate at difflib's default cutoff (0.6) as the hint gen3 appends, or "".
pub fn suggest<S: AsRef<str>>(word: &str, candidates: &[S]) -> String {
    close_match(word, candidates, 0.6).map(|x| format!(" — did you mean '{x}'?")).unwrap_or_default()
}

/// gen3 fleetd/argv.py:92-128 `guard_tail`: once a subverb matched, every remaining word must be a known flag. A `valued`
/// flag takes one value that is not flag-shaped, once; trailing junk refuses naming the first junk word in Python's repr,
/// the nearest-flag hint and the usage, before any work runs, even beside a help word; a clean tail with -h/--help is the
/// usage. None: proceed; Some((0, usage)): the help answer; Some((2, why)): the refusal.
pub fn guard_tail<S: AsRef<str>>(prog: &str, args: &[S], flags: &[&str], valued: &[&str], usage: &str) -> Option<(i32, String)> {
    let (mut junk, mut want_help, mut seen) = (None, false, Vec::new());
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_ref();
        if matches!(word, "-h" | "--help") {
            want_help = true;
        } else if valued.contains(&word) {
            if seen.contains(&word) {
                return Some((2, format!("{prog}: duplicate {word}")));
            }
            seen.push(word);
            if args.get(i + 1).is_none_or(|next| next.as_ref().starts_with('-')) {
                return Some((2, format!("{prog}: {word} wants a value")));
            }
            i += 1;
        } else if !flags.contains(&word) && junk.is_none() {
            junk = Some(word);
        }
        i += 1;
    }
    if let Some(first) = junk {
        let known: Vec<&str> = flags.iter().chain(valued).copied().collect();
        let tail = if usage.is_empty() { String::new() } else { format!(" ({usage})") };
        return Some((2, format!("{prog}: unknown arg {}{}{tail}", crate::text::repr(first), suggest(first, &known))));
    }
    want_help.then(|| (0, if usage.is_empty() { prog.to_owned() } else { usage.to_owned() }))
}

/// argv.LONG: `--name`.
fn long_flag(name: &str) -> bool {
    name.strip_prefix("--").is_some_and(|n| n.starts_with(|c: char| c.is_ascii_alphabetic()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// argv.unknown_flag then unknown_flag_refusal: the refusal of the first long flag before a bare `--` that `prog` does not
/// read, or None. `text_at`: the positional the verb's text starts at, past which a flag-shaped word is text unless it
/// nearly spells a real flag.
pub fn unknown_flag(prog: &str, args: &[String], switches: &[&str], valued: &[&str], text_at: Option<usize>, rest: &[&str]) -> Option<String> {
    let mut known: Vec<&str> = switches.iter().chain(valued).chain(rest).copied().collect();
    known.sort_unstable();
    known.dedup();
    let cutoff = if text_at.is_some() { 0.75 } else { 0.6 };
    let (mut words, mut i) = (0usize, 0usize);
    let mut found = None;
    while i < args.len() {
        let word = args[i].as_str();
        if word == "--" || rest.contains(&word) {
            break;
        }
        if valued.contains(&word) {
            i += 2;
            continue;
        }
        let name = word.split('=').next().unwrap_or(word);
        if !known.contains(&word) && long_flag(name) {
            let near = close_match(name, &known, cutoff);
            if known.contains(&name) {
                found = Some((word, Some(name.to_string())));
                break;
            }
            if text_at.is_none_or(|at| words <= at) || near.is_some() {
                found = Some((word, near));
                break;
            }
        } else if !word.starts_with('-') {
            words += 1;
        }
        i += 1;
    }
    let (word, near) = found?;
    let said = match near {
        Some(near) if word.split('=').next() == Some(near.as_str()) => format!("write it `{near} VALUE`: {prog} reads no `=` form"),
        Some(near) => format!("did you mean: {near}"),
        None => {
            let flags: Vec<&str> = known.iter().copied().filter(|f| *f != "-h" && *f != "--help").collect();
            if flags.is_empty() {
                format!("{prog} takes no flags")
            } else {
                format!("{prog} takes {}", flags.join(", "))
            }
        }
    };
    let tail = if text_at.is_some() { "; a flag-shaped word meant as text goes after `--`, or on stdin" } else { "" };
    Some(format!("unknown flag {word} for '{prog}'; {said}{tail}"))
}
