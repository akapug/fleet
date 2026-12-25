//! A word is `<seat>=<flag>`: one launch flag for the one seat it names, read by seat name so one
//! seat's flags never reach another's line. `{seat_dir}` fills with the seat's own folder
//! (`<_global>/seats/<seat>`) and `{start}` with a fresh token per start; every other brace stays
//! as written. A flag that would loosen the seat's permissions, carry a login or name its session
//! is refused by name, here at write time and again at the start (a hand-edited settings file never
//! gets past the second door).

/// The words setting: `<seat>=<flag>` words, one flag a word.
pub const KEY: &str = "seat.launch_flags";
/// The keep-days word the per-start sweep reads: files a `{start}` flag pattern names are removed
/// once they are older than this many days.
pub const KEEP_DAYS_KEY: &str = "seat.launch_flags_keep_days";
/// The seat's own folder placeholder.
pub const SEAT_DIR: &str = "{seat_dir}";
/// The per-start token placeholder.
pub const START: &str = "{start}";

/// The flag names a start may never carry, each with what it would do. Matched on the flag's name
/// (the word up to its first `=`), exactly as a CLI parses it.
const REFUSED: &[(&str, &str)] = &[
    ("--dangerously-skip-permissions", "it skips every permission prompt the seat's mode stands for"),
    ("--permission-mode", "the seat's permission mode is seat.launch_permission_mode's alone; a word here would override it"),
    ("--allowedTools", "it pre-approves tools outside the seat's permission mode"),
    ("--allowed-tools", "it pre-approves tools outside the seat's permission mode"),
    ("--resume", "the session a start runs is fleet's own, off the seat's record"),
    ("--continue", "the session a start runs is fleet's own, off the seat's record"),
    ("-c", "the session a start runs is fleet's own, off the seat's record"),
    ("--session-id", "the session a start runs is fleet's own, off the seat's record"),
    ("--fork-session", "the session a start runs is fleet's own, off the seat's record"),
    ("--login", "a launch flag never carries a login"),
    ("--logout", "a launch flag never carries a login"),
    ("--oauth", "a launch flag never carries a login"),
    ("--authenticate", "a launch flag never carries a login"),
    ("--auth", "a launch flag never carries a login"),
    ("--api-key", "a launch flag never carries a credential"),
    ("--auth-token", "a launch flag never carries a credential"),
    ("--access-token", "a launch flag never carries a credential"),
    ("--bearer", "a launch flag never carries a credential"),
];

/// Substrings of a flag's lowercased name that mark it as a credential carrier even when the exact
/// spelling is not listed (`--aws-secret-access-key`, `--openai-api-key`, ...).
const CREDENTIAL_PARTS: [&str; 8] = [
    "token", "secret", "password", "credential", "apikey", "api_key", "private_key", "private-key",
];

/// The name a flag answers to: the word up to its first `=` (`--opt=a=b` is `--opt`).
fn flag_name(flag: &str) -> &str {
    flag.split('=').next().unwrap_or(flag)
}

/// Why `flag` may not ride a start's line, or None when it may. The refusal names the flag and the
/// rule it breaks; the caller names the seat and the word it came from.
pub fn refused(flag: &str) -> Option<&'static str> {
    let name = flag_name(flag);
    if let Some((_, why)) = REFUSED.iter().find(|(n, _)| *n == name) {
        return Some(why);
    }
    let lower = name.to_ascii_lowercase();
    CREDENTIAL_PARTS
        .iter()
        .find(|part| lower.contains(**part))
        .map(|_| "it can carry a credential, and a launch flag never does")
}

/// `flag` with `{seat_dir}` and `{start}` filled; every other brace stays as written.
pub fn expand(flag: &str, seat_dir: &str, start: &str) -> String {
    flag.replace(SEAT_DIR, seat_dir).replace(START, start)
}

/// The glob a start's sweep matches for one flag template, or None when the flag names no per-start
/// file under the seat's folder. Only a flag whose VALUE — the whole word, or what follows its
/// first `=` — is a `{seat_dir}`-rooted path carrying `{start}` qualifies: a stable path the flag
/// writes every start is never a sweep's file, and a path outside the seat's folder is never swept.
pub fn sweep_pattern(flag: &str, seat_dir: &str) -> Option<String> {
    let value = if flag.starts_with(SEAT_DIR) {
        flag
    } else {
        flag.split_once('=')?.1
    };
    if !value.starts_with(SEAT_DIR) || !value.contains(START) {
        return None;
    }
    let pattern = value.replace(SEAT_DIR, seat_dir).replace(START, "*");
    // The path must stay inside the seat's folder: `{seat_dir}` alone would also prefix a sibling
    // (`<seat>-other`), so the next character has to be the folder's own separator.
    let rest = pattern.strip_prefix(seat_dir)?;
    if !rest.starts_with('/') {
        return None;
    }
    Some(pattern)
}

/// The settings-grammar check for one `seat.launch_flags` word: `<seat>=<flag>` with a seat name,
/// a flag that starts with `-`, no control characters, and nothing on the refused list.
pub fn word_error(word: &str) -> Option<String> {
    let Some((seat, flag)) = word.split_once('=') else {
        return Some("the word names no seat (`<seat>=<flag>`)".to_string());
    };
    if !crate::seat_name::valid_name(seat) {
        return Some(format!("{seat:?} is no seat name (1-64 of [A-Za-z0-9._-], never . or ..)"));
    }
    if flag.is_empty() {
        return Some("the word carries no flag".to_string());
    }
    if !flag.starts_with('-') {
        return Some(format!("{flag:?} is no flag: a word's value starts with -"));
    }
    if flag.chars().any(|c| c.is_control()) {
        return Some("the flag carries a control character".to_string());
    }
    if flag.len() > 4096 {
        return Some("the flag is longer than 4096 characters".to_string());
    }
    refused(flag).map(|why| format!("{flag}: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refused_names_and_credential_shapes_are_named() {
        for flag in ["--dangerously-skip-permissions", "--permission-mode=x", "--allowedTools=Bash", "--resume=x", "-c", "--login", "--api-key=x", "--auth-token=x"] {
            assert!(refused(flag).is_some(), "{flag} is refused");
        }
        for flag in ["--mock-time", "--debug-file=/x/y.log", "--model=claude-opus-5-6", "--name=seat", "-v", "--max-turns=3"] {
            assert_eq!(refused(flag), None, "{flag} rides");
        }
        assert!(refused("--aws-secret-access-key=x").is_some(), "a credential shape is refused by its parts");
        assert!(refused("--author=x").is_none(), "--author is no --auth");
    }

    #[test]
    fn the_sweep_pattern_is_only_a_seat_dir_start_path() {
        let dir = "/f/_global/seats/flexy";
        assert_eq!(
            sweep_pattern("--debug-file={seat_dir}/debug-{start}.log", dir),
            Some("/f/_global/seats/flexy/debug-*.log".to_string())
        );
        assert_eq!(sweep_pattern("{seat_dir}/logs/x-{start}", dir), Some("/f/_global/seats/flexy/logs/x-*".to_string()));
        // No {start}: a stable path is never swept. No {seat_dir}: nothing anchors it to the seat's folder.
        assert_eq!(sweep_pattern("--config={seat_dir}/config.json", dir), None);
        assert_eq!(sweep_pattern("--log=/tmp/x-{start}.log", dir), None);
        // A {seat_dir} prefix that is a sibling's folder is not this seat's.
        assert_eq!(sweep_pattern("--x={seat_dir}-other/f-{start}", dir), None);
    }

    #[test]
    fn the_word_grammar_refuses_what_the_start_would() {
        assert!(word_error("flexy=--mock-time").is_none());
        assert!(word_error("flexy=--debug-file={seat_dir}/d-{start}.log").is_none());
        assert!(word_error("no seat=--x").is_some());
        assert!(word_error("flexy=notaflag").is_some());
        assert!(word_error("flexy=--dangerously-skip-permissions").is_some());
        assert!(word_error("flexy=").is_some());
        assert!(word_error("flexy").is_some());
    }
}
