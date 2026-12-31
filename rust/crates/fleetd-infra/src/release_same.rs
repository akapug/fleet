
/// True when `a` and `b` name the same release: equal ignoring ASCII case, or one is a prefix of the
/// other when both are hex SHAs of at least 7 characters. An empty side names no release.
pub fn same_release(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let is_hex_sha = |s: &str| s.len() >= 7 && s.bytes().all(|c| c.is_ascii_hexdigit());
    if is_hex_sha(a) && is_hex_sha(b) {
        let (al, bl) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
        return al.starts_with(&bl) || bl.starts_with(&al);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::same_release;

    #[test]
    fn same_release_answers_the_way_both_follows_answered_today() {
        assert!(same_release("abc1234", "abc1234"));
        assert!(same_release("ABC1234", "abc1234"));
        assert!(same_release("  abc1234  ", "abc1234"));
        assert!(same_release("abc1234def", "abc1234"));
        assert!(same_release("abc1234", "abc1234def"));
        assert!(!same_release("", "abc1234"));
        assert!(!same_release("abc1234", ""));
        assert!(!same_release("abc123", "abc1234")); // six characters: not a SHA, no prefix rule
        assert!(!same_release("v1.2.3", "v1.2.4"));
        assert!(!same_release("abc1234", "abd1234"));
    }
}