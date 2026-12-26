
/// POSIX component glob: `*` never crosses `/`; `**` matches zero or more components.
pub fn glob_matches(path: &str, pattern: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let pats: Vec<&str> = pattern.split('/').collect();
    let m = parts.len();
    let n = pats.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[m][n] = true;
    for j in (0..n).rev() {
        if pats[j] == "**" {
            dp[m][j] = dp[m][j + 1];
        }
    }
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            if pats[j] == "**" {
                dp[i][j] = dp[i][j + 1] || dp[i + 1][j];
            } else {
                // The rest first: it is mostly false, and then this part need not be compared.
                dp[i][j] = dp[i + 1][j + 1] && fnmatch_case(parts[i], pats[j]);
            }
        }
    }
    dp[0][0]
}

/// Python `fnmatch.fnmatchcase(name, pat)`: `*`, `?`, `[...]` and `[!...]`, case-sensitive; `*` and `?` match any character, `/` too, and a `[`
/// with no closing `]` is itself. It goes back only to the last star, so many stars never blow up.
pub fn fnmatch_case(name: &str, pat: &str) -> bool {
    if !pat.contains(['*', '?', '[']) {
        return name == pat;
    }
    let (s, p): (Vec<char>, Vec<char>) = (name.chars().collect(), pat.chars().collect());
    let (mut i, mut j, mut star) = (0, 0, None);
    while i < s.len() {
        let next = match p.get(j) {
            Some('*') => {
                star = Some((j + 1, i));
                j += 1;
                continue;
            }
            Some('?') => Some(j + 1),
            Some('[') => match char_class(s[i], &p, j) {
                Some((hit, next)) => hit.then_some(next),
                None => (s[i] == '[').then_some(j + 1),
            },
            Some(&c) => (s[i] == c).then_some(j + 1),
            None => None,
        };
        if let Some(next) = next {
            (i, j) = (i + 1, next);
        } else if let Some((after, from)) = star {
            (i, j, star) = (from + 1, after, Some((after, from + 1)));
        } else {
            return false;
        }
    }
    p[j..].iter().all(|&c| c == '*')
}

/// Whether `c` is in the class that opens at `p[start]`, and the index after its `]`; None when nothing closes it.
fn char_class(c: char, p: &[char], start: usize) -> Option<(bool, usize)> {
    let negate = p.get(start + 1) == Some(&'!');
    let from = start + 1 + usize::from(negate);
    // A `]` right after the opening is a member, not the end.
    let end = from + 1 + p.get(from + 1..)?.iter().position(|&c| c == ']')?;
    let (mut set, mut hit) = (&p[from..end], false);
    while let Some(&low) = set.first() {
        let range = set.len() > 2 && set[1] == '-';
        hit |= if range { low <= c && c <= set[2] } else { low == c };
        set = &set[if range { 3 } else { 1 }..];
    }
    Some((hit != negate, end + 1))
}

#[cfg(test)]
mod tests {
    use super::{fnmatch_case, glob_matches};

    #[test]
    fn a_name_matches_as_pythons_fnmatchcase_says() {
        let long = "a".repeat(64);
        for (name, pat, want) in [
            ("abc", "a*", true), ("abc", "a?c", true), ("abc", "a?", false), ("", "*", true), ("", "", true), ("", "***", true),
            ("", "?", false), ("abcbcd", "*bc*d", true), ("abc", "a**c", true), ("abc", "a?d", false), ("a/b", "a*", true),
            ("*ab", "*b", true), ("r1", "r[0-9]", true), ("r1", "r[!0-9]", false), ("[x", "[x", true), ("x]", "x[]]", true),
            ("^", "[^a]", true), ("b", "[^a]", false), ("x1", "*[0-9]", true), ("a[1", "*[1", true), ("x", "[]", false),
            (&long, "*a*a*a*a*a*a*a*a*b", false),
        ] {
            assert_eq!(fnmatch_case(name, pat), want, "{name:?} against {pat:?}");
        }
    }

    #[test]
    fn glob_character_classes_match_python_caret_and_bang() {
        // Python fnmatchcase treats a leading caret literally; only `!` negates.
        for (path, pat, want) in [("labels/^", "labels/[^x]", true), ("labels/x", "labels/[^x]", true), ("labels/y", "labels/[^x]", false),
            ("labels/y", "labels/[!x]", true), ("labels/x", "labels/[!x]", false)] {
            assert_eq!(glob_matches(path, pat), want, "{path:?} against {pat:?}");
        }
    }
}
