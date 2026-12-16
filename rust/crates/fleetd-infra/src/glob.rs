//! Repository path globs, one semantics for every reader that names tracked files by pattern (moved from fleetd-fab's
//! steps.rs, gen3 fabd/stepidentity.py's `_matches`, so the declared gate's shard cones in fleetd-gates read paths the
//! same way fab's step identities do): `*`, `?` and `[...]` match within one path component, as Python's
//! `fnmatch.fnmatchcase` does for a name, and a whole `**` component matches zero or more components.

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
                dp[i][j] = fnmatch_case(parts[i], pats[j]) && dp[i + 1][j + 1];
            }
        }
    }
    dp[0][0]
}

/// Python `fnmatch.fnmatchcase` over one name: `*`, `?`, `[...]` and `[!...]`, case-sensitive.
pub fn fnmatch_case(name: &str, pat: &str) -> bool {
    let s: Vec<char> = name.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    let mut memo = vec![vec![None; p.len() + 1]; s.len() + 1];
    fnmatch_rec(&s, &p, 0, 0, &mut memo)
}

fn fnmatch_rec(s: &[char], p: &[char], i: usize, j: usize, memo: &mut [Vec<Option<bool>>]) -> bool {
    if let Some(res) = memo[i][j] {
        return res;
    }
    let res = if j == p.len() {
        i == s.len()
    } else {
        match p[j] {
            '*' => fnmatch_rec(s, p, i, j + 1, memo) || (i < s.len() && fnmatch_rec(s, p, i + 1, j, memo)),
            '?' => i < s.len() && fnmatch_rec(s, p, i + 1, j + 1, memo),
            '[' => {
                if let Some((matched, next_j)) = match_char_class(s.get(i).copied(), p, j) {
                    matched && fnmatch_rec(s, p, i + 1, next_j, memo)
                } else {
                    i < s.len() && s[i] == '[' && fnmatch_rec(s, p, i + 1, j + 1, memo)
                }
            }
            c => i < s.len() && s[i] == c && fnmatch_rec(s, p, i + 1, j + 1, memo),
        }
    };
    memo[i][j] = Some(res);
    res
}

fn match_char_class(ch: Option<char>, p: &[char], start: usize) -> Option<(bool, usize)> {
    let mut k = start + 1;
    let negate = if k < p.len() && p[k] == '!' {
        k += 1;
        true
    } else {
        false
    };
    let class_start = k;
    if k < p.len() && p[k] == ']' {
        k += 1;
    }
    while k < p.len() && p[k] != ']' {
        k += 1;
    }
    if k >= p.len() {
        return None;
    }
    let Some(c) = ch else {
        return Some((false, k + 1));
    };
    let mut found = false;
    let mut idx = class_start;
    while idx < k {
        if idx + 2 < k && p[idx + 1] == '-' {
            if c >= p[idx] && c <= p[idx + 2] {
                found = true;
            }
            idx += 3;
        } else {
            if c == p[idx] {
                found = true;
            }
            idx += 1;
        }
    }
    Some((if negate { !found } else { found }, k + 1))
}
