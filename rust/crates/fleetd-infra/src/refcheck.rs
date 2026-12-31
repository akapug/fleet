
/// Validate a full git ref (`refs/...`) per `git-check-ref-format(1)` without rejecting legal nested branch
/// components (e.g. `refs/remotes/origin/release/-v1`, `refs/remotes/origin/foo./bar`).
pub fn valid_full_ref(reference: &str) -> bool {
    if !reference.starts_with("refs/")
        || reference.ends_with('/')
        || reference.ends_with('.')
        || reference.contains("..")
        || reference.contains("@{")
        || reference.bytes().any(|b| b <= 0x20 || b == 0x7f || b"~^:?*[\\".contains(&b))
    {
        return false;
    }
    let parts: Vec<&str> = reference.split('/').collect();
    if parts.len() < 3 || parts[1].starts_with('-') || parts.iter().any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock")) {
        return false;
    }
    match parts[1] {
        "remotes" => parts.len() >= 4 && !parts[2].starts_with('-') && !parts[3].starts_with('-'),
        "heads" => !parts[2].starts_with('-'),
        _ => true,
    }
}

/// A git remote helper prefix (`helper::…` before the first `/` or `[`): git would run it as a transport helper.
fn has_remote_helper_prefix(s: &str) -> bool {
    s.find("::")
        .is_some_and(|i| !s[..i].contains('/') && !s[..i].contains('['))
}

/// One safe git token (a remote name, a branch, a refspec part): non-empty, no leading `-`, no `..`, no
/// remote-helper prefix, and no control, DEL or whitespace byte.
pub fn valid_git_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.contains("..")
        && !has_remote_helper_prefix(s)
        && !s.bytes().any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
}

/// One safe git ref name (a branch or a short ref), on top of [`valid_git_token`]: no leading `/`, `+` or `.`,
/// no trailing `/`, `.`, or `.lock`, no `//`, `/.`, `@{`, and none of `: ~ ^ ? * [ \` anywhere.
pub fn valid_ref_name(s: &str) -> bool {
    valid_git_token(s)
        && !s.starts_with(['/', '+', '.'])
        && !s.ends_with(['/', '.'])
        && !s.ends_with(".lock")
        && !s.contains("//")
        && !s.contains("/.")
        && !s.contains("@{")
        && !s.contains([':', '~', '^', '?', '*', '[', '\\'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_name_refuses_the_shapes_both_callers_refused() {
        for bad in ["", ".x", "a..b", "a//b", "x.lock", "a b"] {
            assert!(!valid_ref_name(bad), "{bad:?} must be refused");
        }
        assert!(valid_ref_name("lane/x"), "lane/x must be taken");
    }

    #[test]
    fn git_token_carries_the_remote_helper_guard_front_held() {
        assert!(!valid_git_token("fd::1"), "fd:: remote helper must be rejected");
        assert!(!valid_git_token("evil::payload"), "arbitrary helper:: must be rejected");
        assert!(valid_git_token("https://[::1]/repo.git"), "IPv6 URL must remain valid");
        assert!(valid_git_token("origin"), "a plain remote name must be taken");
        assert!(!valid_git_token(""), "an empty token must be refused");
        assert!(!valid_git_token("-x"), "a leading dash must be refused");
        assert!(!valid_git_token("a b"), "whitespace must be refused");
    }
}