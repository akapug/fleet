
pub(crate) use fleetd_seats::sessions_catalog::{cv_why, defer, resolve, resume_line, Res};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::FleetSettings;
    use serde_json::json;

    #[test]
    fn shlex_quote_matches_python() {
        use fleetd_seats::sessions_catalog::shlex_quote;
        assert_eq!(shlex_quote("plain-1.2/x"), "plain-1.2/x");
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(shlex_quote("a b"), "'a b'");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
    }

    #[test]
    fn resume_line_matches_catalog() {
        let unset = "env -u CLAUDE_CODE_CHILD_SESSION -u CLAUDE_CODE_SESSION_ID \
                    -u CLAUDE_CODE_BRIDGE_SESSION_ID -u ANTHROPIC_BASE_URL \
                    -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY ";
        let claude = json!({"id":"abcdef12-3456","harness":"claude","cwd":"/nonexistent-dir-xyz"});
        assert_eq!(resume_line(&claude, None), format!("{unset}claude --resume abcdef12-3456"));
        assert_eq!(
            resume_line(&claude, Some("claude-opus-4-6")),
            format!("{unset}claude --model claude-opus-4-6 --resume abcdef12-3456")
        );
        let codex = json!({"id":"abcdef12","harness":"codex"});
        assert_eq!(resume_line(&codex, Some("gpt-5")), format!("{unset}codex resume abcdef12"));
    }

    #[test]
    fn a_short_sid_never_reaches_cv() {
        let dir = std::env::temp_dir();
        let st = FleetSettings::new(&dir, &dir);
        match resolve(&st, &dir, "abc") {
            Res::Why(why) => assert!(why.contains("6+ chars")),
            _ => panic!("expected the length refusal"),
        }
    }
}
