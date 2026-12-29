//! The one line an agent ends a quiet turn with: `ACL<n> // what changed | its project's parts | its face` (fleetd-hooks
//! prompt_lanes.rs asks for it). The compaction's reader of replies and the console's reader of answers leave such a line
//! out ([`is_reply`]), and the console shows what it says; both know one by this reading.

/// What follows `ACL<n> //`, or None for a line that is no status line.
fn body(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("ACL")?.trim_start();
    let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if after.len() == rest.len() { return None; }
    after.trim_start().strip_prefix("//").map(str::trim)
}

pub fn is(line: &str) -> bool { body(line).is_some() }

/// What the line says has changed: without the parts after its first bar, and without `face`, which some agents write
/// before the bar.
pub fn changed<'a>(line: &'a str, face: &str) -> Option<&'a str> {
    let said = body(line)?;
    let said = said.split_once(" | ").map_or(said, |(said, _)| said).trim_end_matches('|').trim_end();
    let said = Some(face.trim()).filter(|f| !f.is_empty()).and_then(|f| said.strip_suffix(f)).unwrap_or(said).trim_end();
    said.chars().any(char::is_alphanumeric).then_some(said)
}

/// Text that says something to whoever asked: not empty, `.`, a bare count or one status line alone.
pub fn is_reply(text: &str) -> bool {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else { return false };
    lines.next().is_some() || !(first == "." || first.bytes().all(|b| b.is_ascii_digit()) || is(first))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_line_gives_what_changed_and_no_part_or_face() {
        assert_eq!(changed("ACL97 // Both runs passed | WIN 99\u{2192} | (o.o)", "(o.o)"), Some("Both runs passed"));
        assert_eq!(changed("  ACL 99 // Restarted in 58 s (o.o) | WIN 99\u{2192}", "(o.o)"), Some("Restarted in 58 s"));
        assert_eq!(changed("ACL4 // One thing (left)", ""), Some("One thing (left)"));
        assert_eq!(changed("ACL4 // (o.o)", "(o.o)"), None, "a face alone says nothing");
        for no in ["ACL // no number", "ACLs 4 // a rule", "4 // fixed it / ACL90", "Both runs passed"] { assert!(!is(no) && changed(no, "").is_none(), "{no}"); }
        assert!(is("ACL97 //"));
        assert_eq!([".", "7", " ACL97 // Both runs passed\n", "Yes, both.", "Yes.\nACL97 // Both runs passed"].map(is_reply), [false, false, false, true, true]);
    }
}
