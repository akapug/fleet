//! Which changes are a danger, by the paths they touch. A pattern that can not be read refuses the whole project at load:
//! a guard that quietly matches nothing looks exactly like a guard.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::path::Path;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::{Deserialize, Serialize};

use crate::kinds::{Danger, Fault};

pub const USAGE: &str = "usage: fleet land danger PROJECT.json PATH...\nWhich of these paths make a change a danger, by the project's own list. Reads only.\nPROJECT.json: the project's settings, or only {\"dangers\": {kind: [pattern, ..]}}";

/// A path pattern from the root of the repository: `*` and `?` within one folder, `**` alone between slashes for any depth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Pattern(String);

impl TryFrom<String> for Pattern {
    type Error = String;
    fn try_from(text: String) -> Result<Self, String> {
        let why = if text.starts_with('!') {
            "a pattern can not take a path off the list"
        } else if text.contains(['[', ']', '{', '}', '\\']) || text.contains(char::is_control) {
            "only *, ? and ** have a meaning; write ? for a bracket in a name"
        } else if text.trim() != text || text.split('/').any(|s| matches!(s, "" | "." | "..")) {
            "it is a path from the root of the repository, with no empty, . or .. step; a folder is written folder/**"
        } else if text.split('/').any(|s| s != "**" && s.contains("**")) {
            "** stands alone between slashes"
        } else {
            return Ok(Self(text));
        };
        Err(format!("the path pattern {text:?} can not be read: {why}"))
    }
}

impl Pattern {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Pattern> for String {
    fn from(p: Pattern) -> Self {
        p.0
    }
}

/// `fleet land danger`: one line a path, so that a list can be tried before a change relies on it.
pub fn say(project: &Path, paths: &[String]) -> Result<Vec<String>, Fault> {
    #[derive(Deserialize)]
    struct List {
        dangers: BTreeMap<Danger, Vec<Pattern>>,
    }
    let unread = |e: String| Fault(format!("{}: {e}", project.display()));
    // fail-open-allow: the error is the answer
    let text = std::fs::read(project).map_err(|e| unread(e.to_string()))?;
    let List { dangers } = serde_json::from_slice(&text).map_err(|e| unread(e.to_string()))?;
    Ok(paths.iter().map(|p| format!("{p}: {:?}", of(&dangers, &BTreeSet::from([p.clone()])))).collect())
}

/// Whether any of `patterns` matches any path in `paths`.
pub fn any(patterns: &[Pattern], paths: &BTreeSet<String>) -> bool {
    first_match(patterns, paths).is_some()
}

/// The first path in `paths` matched by any pattern in `patterns`, if any.
pub fn first_match<'a>(patterns: &[Pattern], paths: &'a BTreeSet<String>) -> Option<&'a str> {
    if paths.is_empty() {
        return None;
    }
    patterns.iter().filter_map(|p| first_matching(&p.0, paths)).min()
}

/// The paths that ALWAYS stay read-first even when `dangers_mode` is `flag`:
/// the self-guard list itself (`danger.rs`), the end-to-end guard test that protects the door,
/// veto list, and KEEP/TAKE OUT buttons (`owner_veto_door_e2e.rs`), and any path on the door/button
/// surface whose 1-line fault plant is not caught by that test (`project.rs`, `console_press.js`), and the script
/// that chooses the door's checks (`scripts/land-secrets-check`).
///
/// Every other file on the door/veto/button surface (`enter.rs`, `kinds.rs`, `desk.rs`, `lands.rs`,
/// `right.rs`, `stand.rs`, `next.rs`, `duty.rs`, `engine_lands.rs`, `work_page.rs`, `veto.rs`,
/// `owner_writes_b2.rs`, `registry.rs`, `door.rs`, `http.rs`, `press.rs`) is guarded by
/// `owner_veto_door_e2e.rs` (mutation-RED proven) and lands flagged under `dangers.guard` instead
/// of blocking read-first.
const SELF_GUARD_PATHS: &[&str] = &[
    "rust/crates/fleetd-land/src/danger.rs",
    "rust/crates/fleetd-land/src/project.rs",
    "rust/crates/fleetd-console/assets/console_press.js",
    "rust/crates/fleetd-front/tests/owner_veto_door_e2e.rs",
    "scripts/land-secrets-check",
];

/// Whether `path` is part of the door, its veto list, or its two buttons.
pub(crate) fn is_self_guard_path(path: &str) -> bool {
    SELF_GUARD_PATHS.contains(&path)
}

/// The dangers of a change that touches these paths. A moved file counts with its old and its new path.
pub fn of(dangers: &BTreeMap<Danger, Vec<Pattern>>, paths: &BTreeSet<String>) -> BTreeSet<Danger> {
    if paths.is_empty() {
        return BTreeSet::new();
    }
    dangers.iter().filter(|(_, patterns)| any(patterns, paths)).map(|(danger, _)| *danger).collect()
}

/// Each danger of a change that touches these paths, paired with the first matching path that raised it.
pub fn why(dangers: &BTreeMap<Danger, Vec<Pattern>>, paths: &BTreeSet<String>) -> BTreeMap<Danger, String> {
    if paths.is_empty() {
        return BTreeMap::new();
    }
    dangers
        .iter()
        .filter_map(|(&danger, patterns)| first_match(patterns, paths).map(|p| (danger, p.to_owned())))
        .collect()
}

/// Whether a file of Rust is the same program before and after, when its test modules are left out. One that can not be read is not.
pub fn only_tests(before: &[u8], after: &[u8]) -> bool {
    program(before).is_some_and(|b| program(after) == Some(b))
}

/// Every comment that says SAFETY, with the lines that go on from it: the words of a file hold no comments. Read off the
/// lines, so one in a string or in a test module counts too, which only asks a reader more.
fn safety(text: &str) -> String {
    let (mut said, mut run, mut depth) = (String::new(), String::new(), 0usize);
    let keep = |run: &mut String, said: &mut String| {
        if run.contains("SAFETY") {
            said.push_str(run);
        }
        run.clear();
    };
    for line in text.lines().map(str::trim) {
        let had_open = depth > 0;
        if !had_open && !line.starts_with("//") {
            keep(&mut run, &mut said);
        }
        let bytes = line.as_bytes();
        let (mut i, mut saw_comment) = (0, had_open);
        while i < bytes.len() {
            if depth == 0 {
                if bytes[i..].starts_with(b"//") {
                    saw_comment = true;
                    break;
                }
                if bytes[i..].starts_with(b"/*") {
                    depth += 1;
                    saw_comment = true;
                    i += 2;
                    continue;
                }
                i += 1;
            } else if bytes[i..].starts_with(b"/*") {
                depth += 1;
                i += 2;
            } else if bytes[i..].starts_with(b"*/") {
                depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
        }
        if saw_comment {
            run.push_str(line);
            run.push('\n');
        }
    }
    keep(&mut run, &mut said);
    said
}

/// The words of a file of Rust, without the modules at its top level that are built for tests alone, and its SAFETY comments.
fn program(text: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(text).ok()?;
    let all: Vec<TokenTree> = text.parse::<TokenStream>().ok()?.into_iter().collect();
    let sharp = |t: &TokenTree| matches!(t, TokenTree::Punct(p) if p.as_char() == '#');
    let within = |t: &TokenTree, by| matches!(t, TokenTree::Group(g) if g.delimiter() == by);
    let for_tests = |t: &TokenTree| t.to_string().split_whitespace().collect::<String>() == "[cfg(test)]";
    let benign = |t: &TokenTree| {
        let TokenTree::Group(g) = t else { return false };
        let mut inner = g.stream().into_iter();
        let Some(TokenTree::Ident(id)) = inner.next() else { return false };
        matches!(id.to_string().as_str(), "allow" | "warn" | "deny" | "forbid" | "expect" | "doc")
            && !matches!(inner.next(), Some(TokenTree::Punct(p)) if p.as_char() == ':')
    };
    let (mut kept, mut rest) = (TokenStream::new(), &all[..]);
    while !rest.is_empty() {
        // An attribute belongs to what comes after all of them, so they stay or go together.
        // Outer attributes expand top-down: anything before `#[cfg(test)]` other than a built-in lint or doc attribute runs in non-test builds and can strip `#[cfg(test)]`.
        let (mut marks, mut tests, mut blocked) = (0, false, false);
        while let [a, b, ..] = &rest[marks..] {
            if !sharp(a) || !within(b, Delimiter::Bracket) {
                break;
            }
            if !tests && !blocked {
                if for_tests(b) {
                    tests = true;
                } else if !benign(b) {
                    blocked = true;
                }
            }
            marks += 2;
        }
        let module = matches!(&rest[marks..], [TokenTree::Ident(word), TokenTree::Ident(_), body, ..] if word == "mod" && within(body, Delimiter::Brace));
        let upto = if tests && module { marks + 3 } else { marks.max(1) };
        if !(tests && module) {
            kept.extend(rest[..upto].iter().cloned());
        }
        rest = &rest[upto..];
    }
    Some(format!("{kept}\n{}", safety(text)))
}

/// The first path in sorted `paths` that `pattern` (already validated by `Pattern::try_from`, so only `*`, `?`,
/// and whole-segment `**` are special) matches. Uses O(log P) prefix pruning on `BTreeSet` and zero-allocation matching.
fn first_matching<'a>(pattern: &str, paths: &'a BTreeSet<String>) -> Option<&'a str> {
    let pats: Vec<&str> = pattern.split('/').collect();
    let has_wild = |s: &str| s.as_bytes().iter().any(|&b| b == b'*' || b == b'?');

    // Count leading literal segments (no `*` or `?`, hence also not `**`).
    let lit_len = pats.iter().take_while(|s| !has_wild(s)).count();

    // Exact literal path: O(log P) lookup.
    if lit_len == pats.len() {
        return paths.get(pattern).map(String::as_str);
    }

    // All remaining segments are `**` (e.g. `**` or `dir/sub/**`): O(log P) prefix check.
    if pats[lit_len..].iter().all(|&s| s == "**") {
        if lit_len == 0 {
            return paths.first().map(String::as_str);
        }
        let prefix = prefix_of(pattern, lit_len);
        if let Some(p) = paths.get(prefix) {
            return Some(p.as_str());
        }
        let mut slash = String::with_capacity(prefix.len() + 1);
        slash.push_str(prefix);
        slash.push('/');
        return paths
            .range::<str, _>((Bound::Included(slash.as_str()), Bound::Unbounded))
            .next()
            .filter(|p| p.starts_with(slash.as_str()))
            .map(String::as_str);
    }

    // Leading literal directory prefix with a non-trivial suffix: only scan the matching range in `BTreeSet`.
    if lit_len > 0 {
        let prefix = prefix_of(pattern, lit_len);
        let mut slash = String::with_capacity(prefix.len() + 1);
        slash.push_str(prefix);
        slash.push('/');
        let rest = &pats[lit_len..];
        let cut = slash.len();
        return paths
            .range::<str, _>((Bound::Included(slash.as_str()), Bound::Unbounded))
            .take_while(|p| p.starts_with(slash.as_str()))
            .find(|p| path_matches(&p[cut..], rest))
            .map(String::as_str);
    }

    // Common case: `**/filename_pat` (one or more leading `**` followed by one non-`**` segment).
    let star_prefix = pats.iter().take_while(|&&s| s == "**").count();
    if star_prefix > 0 && star_prefix + 1 == pats.len() {
        let last_pat = pats[star_prefix];
        return paths
            .iter()
            .find(|p| {
                let file = p.rsplit_once('/').map_or(p.as_str(), |x| x.1);
                seg_matches(file, last_pat)
            })
            .map(String::as_str);
    }

    // General wildcard pattern: zero-allocation two-pointer segment matcher, with a quick last-segment filter when possible.
    let last_pat = *pats.last().unwrap();
    let filter_last = last_pat != "**";
    paths
        .iter()
        .find(|p| {
            if filter_last {
                let file = p.rsplit_once('/').map_or(p.as_str(), |x| x.1);
                if !seg_matches(file, last_pat) {
                    return false;
                }
            }
            path_matches(p, &pats)
        })
        .map(String::as_str)
}

/// First `segments` `/`-separated segments of `pattern` as a slice of `pattern`.
fn prefix_of(pattern: &str, segments: usize) -> &str {
    let mut seen = 0usize;
    for (idx, b) in pattern.bytes().enumerate() {
        if b == b'/' {
            seen += 1;
            if seen == segments {
                return &pattern[..idx];
            }
        }
    }
    pattern
}

/// Zero-allocation POSIX component glob matching `path` against pre-split `pats` (`**` matches 0+ segments).
fn path_matches(path: &str, pats: &[&str]) -> bool {
    let mut cur = Some(path);
    let mut j = 0usize;
    let mut star: Option<(usize, Option<&str>)> = None;
    while let Some(rem) = cur {
        if let Some(&"**") = pats.get(j) {
            star = Some((j + 1, cur));
            j += 1;
            continue;
        }
        let (seg, next_rem) = match rem.split_once('/') {
            Some((head, tail)) => (head, Some(tail)),
            None => (rem, None),
        };
        if let Some(&pat) = pats.get(j) {
            if seg_matches(seg, pat) {
                cur = next_rem;
                j += 1;
                continue;
            }
        }
        if let Some((after, Some(from))) = star {
            let next_from = from.split_once('/').map(|(_, tail)| tail);
            cur = next_from;
            j = after;
            star = Some((after, next_from));
        } else {
            return false;
        }
    }
    pats[j..].iter().all(|&p| p == "**")
}

/// Zero-allocation single-segment glob (`*` and `?` only; `Pattern::try_from` rejects `[...]`).
fn seg_matches(name: &str, pat: &str) -> bool {
    if !pat.as_bytes().iter().any(|&b| b == b'*' || b == b'?') {
        return name == pat;
    }
    if name.is_ascii() && pat.is_ascii() {
        seg_matches_bytes(name.as_bytes(), pat.as_bytes())
    } else {
        seg_matches_unicode(name, pat)
    }
}

fn seg_matches_bytes(s: &[u8], p: &[u8]) -> bool {
    let (mut i, mut j, mut star) = (0, 0, None);
    while i < s.len() {
        match p.get(j) {
            Some(b'*') => {
                star = Some((j + 1, i));
                j += 1;
            }
            Some(b'?') => {
                i += 1;
                j += 1;
            }
            Some(&c) if s[i] == c => {
                i += 1;
                j += 1;
            }
            _ => {
                if let Some((after, from)) = star {
                    i = from + 1;
                    j = after;
                    star = Some((after, from + 1));
                } else {
                    return false;
                }
            }
        }
    }
    p[j..].iter().all(|&b| b == b'*')
}

fn seg_matches_unicode(mut s: &str, mut p: &str) -> bool {
    let mut star: Option<(&str, &str)> = None;
    while let Some(sc) = s.chars().next() {
        match p.chars().next() {
            Some('*') => {
                p = &p[1..];
                star = Some((p, s));
            }
            Some('?') => {
                s = &s[sc.len_utf8()..];
                p = &p[1..];
            }
            Some(pc) if sc == pc => {
                s = &s[sc.len_utf8()..];
                p = &p[pc.len_utf8()..];
            }
            _ => {
                if let Some((after, from)) = star {
                    let fc = from.chars().next().unwrap();
                    let next_from = &from[fc.len_utf8()..];
                    s = next_from;
                    p = after;
                    star = Some((after, next_from));
                } else {
                    return false;
                }
            }
        }
    }
    p.bytes().all(|b| b == b'*')
}

#[cfg(test)]
mod self_guard_tests {
    use super::*;

    #[test]
    fn self_guard_keeps_list_e2e_test_and_uncovered_paths_and_excludes_test_guarded_files() {
        for kept in [
            "rust/crates/fleetd-land/src/danger.rs",
            "rust/crates/fleetd-land/src/project.rs",
            "rust/crates/fleetd-console/assets/console_press.js",
            "rust/crates/fleetd-front/tests/owner_veto_door_e2e.rs",
            "scripts/land-secrets-check",
        ] {
            assert!(is_self_guard_path(kept), "expected kept self-guard path: {kept}");
        }
        for removed in [
            "rust/crates/fleetd-land/src/enter.rs",
            "rust/crates/fleetd-land/src/kinds.rs",
            "rust/crates/fleetd-land/src/desk.rs",
            "rust/crates/fleetd-land/src/unread.rs",
            "rust/crates/fleetd-land/src/unread_book.rs",
            "rust/crates/fleetd-land/src/lands.rs",
            "rust/crates/fleetd-land/src/right.rs",
            "rust/crates/fleetd-gates/src/land/stand.rs",
            "rust/crates/fleetd-gates/src/land/next.rs",
            "rust/crates/fleetd-gates/src/land/duty.rs",
            "rust/crates/fleetd-console/src/engine_lands.rs",
            "rust/crates/fleetd-console/src/work_page.rs",
            "rust/crates/fleetd-console/src/veto.rs",
            "rust/crates/fleetd-console/src/owner_writes_b2.rs",
            "rust/crates/fleetd-console/src/registry.rs",
            "rust/crates/fleetd-console/src/door.rs",
            "rust/crates/fleetd-console/src/http.rs",
            "rust/crates/fleetd-console/src/press.rs",
        ] {
            assert!(!is_self_guard_path(removed), "removed path must not stay in SELF_GUARD_PATHS: {removed}");
        }
        assert_eq!(SELF_GUARD_PATHS.len(), 5);
    }
}
