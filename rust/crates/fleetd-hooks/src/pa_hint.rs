//! The assistant tool's `pa` call a hook's answer names (store premise fix-and-build-briefs, cred-steward-seat-next DM
//! eee543553983, 12-12): fleet seats rarely reached for the configured pa call at the moment it would help, because no
//! refusal ever named it. Two answers name it now, each from a setting a team can change:
//!
//! - a refusal of a hub-heavy call (`judge.pa_equivalent_rules`: hub-cost, hub-load-guard) names the pa call that does
//!   the same job off the hub, picked by the call's program from `judge.pa_equivalents` (`SHAPE=TEXT` rows; the longest
//!   shape that opens a command wins, and a built-in tool's row is its tool name);
//! - a brief-lines refusal that lacks ANGLES names `classbrief.pa_angle`, an ANGLES line whose third angle is a pa call
//!   (`angles.named` counts `pa: <call> <target>` as the angle `pa`).
//!
//! Both are gen5-only text appended by the composer (`hosted.rs`), never by the rules, whose texts are held to gen3's
//! recorded answers (`tests/gen3_rule_parity.rs`).
//!
//! A hint leaves the habit standing: the seat reads the line and retypes `git grep` (meta DM fa071bb6, 12-14: about 29k
//! grep / git grep / rg calls a day). So a heavy `git grep` the hub-cost rule admits (it wraps the call in its measuring
//! trap) can run through the configured assistant grep with the same words instead
//! ([`PaHints::grep_rewrite`], `hub_cost.rewrite_grep_to_pa`, `assistant.command`): the configured tool answers git
//! grep's own argv shape in one process and prints exactly what `git grep` prints, and leaves any
//! shape it does not read to `git grep` itself. The rewrite is taken only
//! where that holds without guessing: the configured binary resolves on the caller's PATH (spelled by its whole path, so the shell
//! runs the binary checked here), the words are git grep's shape (a short
//! flag or a `--` (else the assistant grep reads them as its own search form) and every option is one it parses.
//! A refusal stays a refusal: the rules after a refusing rule never ran, so no rewrite may stand in for their answers,
//! and the grep and rg walks the hub refuses (a root outside any checkout) are not git grep's output to begin with.

use serde_json::{Map, Value};


/// `judge.pa_equivalents` default: none — a team ships its own `SHAPE=TEXT` rows (an overlay's
/// `judge.pa_equivalents` carries the texts that name its assistant tool's calls).
pub fn default_equivalents() -> Vec<String> {
    Vec::new()
}

/// `judge.pa_equivalent_rules` default: the rules whose refusal of a heavy call names its pa equivalent.
pub const DEFAULT_RULES: &[&str] = &["hub-cost", "hub-load-guard"];

/// `hub_cost.rewrite_grep_to_pa` default: off — a heavy `git grep` runs as written unless a team turns the rewrite on.
pub const DEFAULT_REWRITE_GREP: bool = false;

/// The rung a `git grep` rewritten to the configured assistant grep is counted under in the friction ledger
/// (`<friction.bypass_prefix>rewrite.hub-cost.pa-grep`, kind `rewrite`; `fleet friction` counts it).
pub const GREP_REWRITE_RUNG: &str = "hub-cost.pa-grep";

/// The note a rewritten call carries, so the seat reading an unexpected line knows what ran.
pub const GREP_REWRITE_NOTE: &str = "[fleet hub-cost] this `git grep` ran as the configured assistant grep with the same \
words: the same stdout and exit code, from one process (hub_cost.rewrite_grep_to_pa).";

/// `classbrief.pa_angle` default: none — a team ships the ANGLES line that names its assistant call.
pub const DEFAULT_ANGLE: &str = "";

/// What the composer reads: rows parsed once from the settings.
#[derive(Clone, Debug, Default)]
pub struct PaHints {
    /// `(shape words, text)` from `judge.pa_equivalents`.
    pub equivalents: Vec<(Vec<String>, String)>,
    /// `judge.pa_equivalent_rules`.
    pub rules: Vec<String>,
    /// `classbrief.pa_angle`; empty names none.
    pub angle: String,
    /// `hub_cost.rewrite_grep_to_pa`: whether a heavy `git grep` runs as the configured assistant grep
    /// ([`Self::grep_rewrite`]).
    pub rewrite_grep: bool,
    /// `assistant.command`: the configured call's words (binary first, then its subcommand path), e.g.
    /// `["<tool>", "pa"]`; empty leaves the rewrite and every pa hint off.
    pub assistant: Vec<String>,
}

impl PaHints {
    /// The shipped defaults.
    pub fn shipped() -> Self {
        Self::from_parts(&default_equivalents(), &DEFAULT_RULES.iter().map(|s| s.to_string()).collect::<Vec<_>>(), DEFAULT_ANGLE)
    }

    pub fn from_parts(rows: &[String], rules: &[String], angle: &str) -> Self {
        let equivalents = rows
            .iter()
            .filter_map(|row| row.split_once('='))
            .map(|(shape, text)| (shape.split_whitespace().map(str::to_owned).collect::<Vec<_>>(), text.trim().to_owned()))
            .filter(|(shape, text)| !shape.is_empty() && !text.is_empty())
            .collect();
        Self {
            equivalents,
            rules: rules.iter().map(|r| r.trim().to_owned()).filter(|r| !r.is_empty()).collect(),
            angle: angle.trim().to_owned(),
            rewrite_grep: DEFAULT_REWRITE_GREP,
            assistant: Vec::new(),
        }
    }

    /// The pa line for a refusal by `rule` of the call whose tool is `tool` and whose payload is `payload`, if any.
    pub fn for_refusal(&self, rule: &str, payload: &Map<String, Value>) -> Option<&str> {
        if !self.rules.iter().any(|r| r == rule) {
            return None;
        }
        let tool = payload.get("tool_name").and_then(Value::as_str)?;
        let input = payload.get("tool_input");
        if !matches!(tool, "Bash" | "Monitor") {
            return self.equivalents.iter().find(|(shape, _)| shape.len() == 1 && shape[0] == tool).map(|(_, text)| text.as_str());
        }
        let command = input.and_then(|i| i.get("command")).and_then(Value::as_str)?;
        let mut best: Option<&(Vec<String>, String)> = None;
        for words in commands(command) {
            for row in &self.equivalents {
                if opens(&words, &row.0) && best.is_none_or(|b| row.0.len() > b.0.len()) {
                    best = Some(row);
                }
            }
            if best.is_some() {
                break;
            }
        }
        best.map(|(_, text)| text.as_str())
    }

    /// The call's command with each `git grep` spelled as the configured assistant grep (`assistant.command` plus
    /// `grep`), when `rule`'s heavy admission of a Bash call may run that way: the switch is on, `rule` is one of
    /// `judge.pa_equivalent_rules`, `assistant.command` names a binary that resolves on `path` (the
    /// caller's PATH), and every `git grep` in the command is one the lexical scan finds
    /// (`fleetd_infra::shell::spans_opening`) where the shell reader does, in git grep's shape with the options the configured grep parses ([`answered_shape`]). None leaves the call as it was.
    pub fn grep_rewrite(&self, rule: &str, payload: &Map<String, Value>, path: Option<&str>) -> Option<String> {
        if !self.rewrite_grep || !self.rules.iter().any(|r| r == rule) {
            return None;
        }
        if payload.get("tool_name").and_then(Value::as_str) != Some("Bash") {
            return None;
        }
        let command = payload.get("tool_input")?.get("command")?.as_str()?;
        let starts = fleetd_infra::shell::spans_opening(command, &["git", "grep"])?;
        if starts.is_empty() {
            return None;
        }
        // The binary is spelled by the path the check found, so the shell runs the one checked here, whatever PATH its
        // own startup files leave it.
        let (binary, tail) = self.assistant.split_first()?;
        let tool = tool_on(path?, binary)?;
        let tail = if tail.is_empty() { String::new() } else { format!(" {}", tail.join(" ")) };
        // The shell reader's own reading of the same text must find the same git greps, each a plain top-level command
        // (no assignment or wrapper before it, which the spelling below would not carry), and each in an answered shape.
        let read = fleetd_infra::shell::read(command, None, &std::collections::BTreeMap::new(), 4);
        if read.unread.is_some() {
            return None;
        }
        let greps: Vec<&fleetd_infra::shell::Command> = read
            .commands
            .iter()
            .filter(|c| c.program() == "git")
            .filter(|c| c.args().first().is_some_and(|w| !w.dynamic && w.text == "grep"))
            .collect();
        if greps.len() != starts.len()
            || greps.iter().any(|c| c.words[0].text != "git" || !c.assigns.is_empty() || !c.wrapped.is_empty() || !answered_shape(&c.args()[1..]))
        {
            return None;
        }
        let mut out = String::with_capacity(command.len() + 16 * starts.len());
        let mut at = 0;
        for (start, end) in starts {
            out.push_str(&command[at..start]);
            out.push_str(&tool);
            out.push_str(&tail);
            out.push_str(" grep");
            at = end;
        }
        out.push_str(&command[at..]);
        Some(out)
    }
}

/// The configured assistant binary the shell would run from `path`: the first PATH directory holding an executable
/// `name`, with no relative or empty entry before it (that one is the cwd's, which this cannot read), spelled whole
/// when its every byte needs no shell quoting.
fn tool_on(path: &str, name: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    for dir in path.split(':') {
        if !dir.starts_with('/') {
            return None;
        }
        let exe = format!("{}/{}", dir.trim_end_matches('/'), name);
        let meta = std::fs::metadata(&exe);
        if meta.as_ref().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0) {
            return exe.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._+-".contains(&b)).then_some(exe);
        }
    }
    None
}

/// The configured assistant grep's own shape check over git grep's words after `grep`: true when the words carry a short
/// flag or a `--` (else the assistant grep reads them as its own search form) and every option is one it answers.
/// An option word the shell could change (an expansion or a glob) ends the options as the pattern would: both programs
/// read the same expanded words, so only whether the assistant grep answers them itself, never what is printed, rides on it.
fn answered_shape(words: &[fleetd_infra::shell::Word]) -> bool {
    const FLAGS: &str = "nlciwvEGFhHaIqr";
    const LONG: &[&str] = &[
        "line-number", "count", "files-with-matches", "name-only", "ignore-case", "word-regexp", "invert-match",
        "extended-regexp", "basic-regexp", "fixed-strings", "text", "quiet", "recursive", "no-color",
    ];
    let digits = |t: &str| !t.is_empty() && t.len() <= 9 && t.bytes().all(|b| b.is_ascii_digit());
    let literal = |w: &fleetd_infra::shell::Word| !w.dynamic && !w.glob;
    let mut shaped = false;
    let mut patterns = 0;
    let mut i = 0;
    while let Some(word) = words.get(i) {
        if !literal(word) {
            break;
        }
        let token = word.text.as_str();
        if token == "--" || token == "-" || !token.starts_with('-') {
            break;
        }
        if let Some(long) = token.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            match name {
                _ if value.is_none() && LONG.contains(&name) => {}
                "color" if value == Some("never") => {}
                "after-context" | "before-context" | "context" => {
                    let value = match value {
                        Some(value) => value,
                        None => {
                            i += 1;
                            match words.get(i) {
                                Some(w) if literal(w) => w.text.as_str(),
                                _ => return false,
                            }
                        }
                    };
                    if !digits(value) {
                        return false;
                    }
                }
                _ => return false,
            }
            i += 1;
            continue;
        }
        shaped = true;
        let cluster = &token[1..];
        for (at, c) in cluster.char_indices() {
            if FLAGS.contains(c) {
                continue;
            }
            if !matches!(c, 'e' | 'A' | 'B' | 'C') {
                return false;
            }
            let rest = &cluster[at + 1..];
            let value = if rest.is_empty() {
                i += 1;
                match words.get(i) {
                    Some(w) if literal(w) => w.text.as_str(),
                    _ => return false,
                }
            } else {
                rest
            };
            if c == 'e' {
                patterns += 1;
            } else if !digits(value) {
                return false;
            }
            break;
        }
        i += 1;
    }
    if patterns == 0 {
        if words.get(i).is_some_and(|w| literal(w) && w.text == "--") {
            shaped = true;
            i += 1;
        }
        if words.get(i).is_none() {
            return false;
        }
        i += 1;
    }
    shaped || words[i.min(words.len())..].iter().any(|w| literal(w) && w.text == "--")
}

/// Whether a command's words (program first) open with `shape`: the program by its basename, then each shape word,
/// past a rustup toolchain word (`cargo +nightly run` runs `cargo run`).
fn opens(words: &[String], shape: &[String]) -> bool {
    let Some((program, rest)) = words.split_first() else { return false };
    let base = program.rsplit('/').next().unwrap_or(program);
    if base != shape[0] {
        return false;
    }
    let mut rest = rest.iter().filter(|w| !w.starts_with('+'));
    shape[1..].iter().all(|want| rest.next().is_some_and(|w| w == want))
}

const WRAPPERS: &[&str] = &["sudo", "env", "time", "nice", "nohup", "command", "exec", "builtin", "timeout", "xargs", "ionice", "chrt"];

/// Each simple command's words, program first: split at shell separators, quotes dropped, past assignments and the
/// wrappers above with their flags and numeric arguments. A reading for picking a hint, never for judging a call.
fn commands(command: &str) -> Vec<Vec<String>> {
    command
        .split(['\n', ';', '&', '|', '(', ')', '`', '{', '}'])
        .filter_map(|segment| {
            let mut words = segment
                .split_whitespace()
                .map(|w| w.trim_matches(['\'', '"', '\\']).to_owned())
                .filter(|w| !w.is_empty())
                .peekable();
            let mut wrapped = false;
            while let Some(word) = words.peek() {
                let assignment = word.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.starts_with(|c: char| c.is_ascii_digit())
                });
                let base = word.rsplit('/').next().unwrap_or(word);
                if assignment || WRAPPERS.contains(&base) || (wrapped && (word.starts_with('-') || word.starts_with(|c: char| c.is_ascii_digit()))) {
                    wrapped |= WRAPPERS.contains(&base);
                    words.next();
                } else {
                    break;
                }
            }
            let words: Vec<String> = words.collect();
            (!words.is_empty()).then_some(words)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn payload(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn bash(command: &str) -> Map<String, Value> {
        payload(json!({"tool_name": "Bash", "tool_input": {"command": command}}))
    }

    /// A configured team: equivalents naming a fake `astool pa` call, the two hub rules, the angle, the rewrite on.
    fn configured() -> PaHints {
        let rows = vec![
            "rustc=pa: a Rust snippet runs on a build node: `astool pa run --language rust`".to_string(),
            "cargo=pa: a Rust snippet runs on a build node: `astool pa run --language rust`".to_string(),
            "grep=pa: search through the assistant daemon: `astool pa grep 'PATTERN' --path <dir>`".to_string(),
            "egrep=pa: search through the assistant daemon: `astool pa grep 'PATTERN' --path <dir>`".to_string(),
            "rg=pa: search through the assistant daemon: `astool pa grep 'PATTERN' --path <dir>`".to_string(),
            "Grep=pa: search through the assistant daemon: `astool pa grep 'PATTERN' --path <dir>`".to_string(),
            "find=pa: list files through the assistant daemon: `astool pa nav --action list_files`".to_string(),
            "fd=pa: list files through the assistant daemon: `astool pa nav --action list_files`".to_string(),
            "Glob=pa: list files through the assistant daemon: `astool pa nav --action list_files`".to_string(),
        ];
        let mut hints = PaHints::from_parts(&rows, &["hub-cost".to_string(), "hub-load-guard".to_string()], "pa: astool pa refs <name>");
        hints.rewrite_grep = true;
        hints.assistant = vec!["astool".to_string(), "pa".to_string()];
        hints
    }

    #[test]
    fn a_hub_cost_refusal_of_each_shape_names_its_pa_call() {
        let hints = configured();
        for (command, says) in [
            ("rustc /tmp/x.rs -o /tmp/x", "astool pa run --language rust"),
            ("cd /w && RUSTFLAGS=-g cargo +nightly run --release", "astool pa run --language rust"),
            ("timeout 30s cargo test -p foo", "astool pa run --language rust"),
            ("grep -rn needle /home", "astool pa grep 'PATTERN' --path <dir>"),
            ("echo x; rg -n needle ~", "astool pa grep 'PATTERN' --path <dir>"),
            ("sudo find / -name '*.rs' | head", "--action list_files"),
        ] {
            let line = hints.for_refusal("hub-cost", &bash(command)).unwrap_or_else(|| panic!("{command}: no pa line"));
            assert!(line.starts_with("pa: ") && line.contains(says), "{command}: {line}");
        }
        let grep_tool = payload(json!({"tool_name": "Grep", "tool_input": {"pattern": "x", "path": "/"}}));
        assert!(hints.for_refusal("hub-cost", &grep_tool).is_some_and(|l| l.contains("astool pa grep")));
        let glob_tool = payload(json!({"tool_name": "Glob", "tool_input": {"pattern": "**/*.rs", "path": "/"}}));
        assert!(hints.for_refusal("hub-cost", &glob_tool).is_some_and(|l| l.contains("list_files")));
    }

    #[test]
    fn shipped_defaults_name_nothing_and_no_pa_line_for_another_rule_or_program() {
        // The shipped catalog carries no equivalents, so a reader without an overlay names no call.
        assert!(PaHints::shipped().equivalents.is_empty() && PaHints::shipped().angle.is_empty() && !PaHints::shipped().rewrite_grep);
        let hints = configured();
        // A credential guard's refusal never suggests a way around it.
        assert_eq!(hints.for_refusal("credential-read", &bash("grep -r token ~/.ssh")), None);
        assert_eq!(hints.for_refusal("hub-cost", &bash("make -j8")), None);
        assert_eq!(hints.for_refusal("hub-cost", &bash("git grep -n x")), None);
        assert_eq!(PaHints::from_parts(&[], &["hub-cost".into()], "").for_refusal("hub-cost", &bash("rustc x.rs")), None);
    }

    /// The shipped catalog and this module's defaults are one text: a reader without the setting reads what it ships.
    #[test]
    fn the_shipped_settings_hold_these_defaults() {
        let shipped: Value = serde_json::from_str(include_str!("../../fleetd-store/src/settings/shipped_fleet.json")).unwrap();
        let default = |key: &str| shipped["keys"][key]["default"].clone();
        assert_eq!(default("judge.pa_equivalents"), json!(default_equivalents()));
        assert_eq!(default("judge.pa_equivalent_rules"), json!(DEFAULT_RULES));
        assert_eq!(default("classbrief.pa_angle"), json!(DEFAULT_ANGLE));
        assert_eq!(default("hub_cost.rewrite_grep_to_pa"), json!(DEFAULT_REWRITE_GREP));
    }

    fn words(text: &str) -> Vec<fleetd_infra::shell::Word> {
        let read = fleetd_infra::shell::read(&format!("git grep {text}"), None, &Default::default(), 4);
        read.commands[0].args()[1..].to_vec()
    }

    #[test]
    fn answered_shapes_are_the_assistant_greps_own() {
        for text in [
            "-n needle", "-nE 'a|b' -- rust", "-l -w x origin/main -- rust go", "-c '<<<<<<<' f.rs", "needle -- src",
            "-e a -e b", "-A3 x", "-C 2 x", "--context=2 -n x", "--count -i x -- a", "-n \"$pat\" -- src", "-- -x",
            "--color=never -n x",
        ] {
            assert!(answered_shape(&words(text)), "{text}");
        }
        for text in [
            "needle", "needle src", "-o x", "-m1 x", "-P x", "--and -e a -e b", "-A x y", "--context x", "-Ax y", "-n",
            "$OPTS needle", "--color=always -n x", "-f pats",
        ] {
            assert!(!answered_shape(&words(text)), "{text}");
        }
    }

    #[test]
    fn a_heavy_git_grep_is_spelled_the_assistant_grep_only_where_it_resolves() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("g5-pa-grep-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("astool");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let on = format!("/nonexistent:{}:/usr/bin", dir.display());
        let hints = configured();
        let call = |c: &str, path: &str| hints.grep_rewrite("hub-cost", &bash(c), Some(path));
        let exe = exe.display();
        assert_eq!(
            call("cd /r && git grep -n 'a b' -- src | head -3", &on),
            Some(format!("cd /r && {exe} pa grep -n 'a b' -- src | head -3"))
        );
        assert_eq!(call("git grep -n x; git grep -c y -- z", &on), Some(format!("{exe} pa grep -n x; {exe} pa grep -c y -- z")));
        // One git grep it cannot take leaves the whole command as typed.
        assert_eq!(call("git grep -n x; git grep -o y", &on), None);
        assert_eq!(call("git grep -n x", "/usr/bin:/bin"), None);
        assert_eq!(call("git grep -n x", &format!(":{}", dir.display())), None);
        assert_eq!(hints.grep_rewrite("credential-read", &bash("git grep -n x"), Some(&on)), None);
        // No configured command, or the switch off, leaves the call as typed.
        let unconfigured = PaHints { assistant: Vec::new(), ..configured() };
        assert_eq!(unconfigured.grep_rewrite("hub-cost", &bash("git grep -n x"), Some(&on)), None);
        let off = PaHints { rewrite_grep: false, ..configured() };
        assert_eq!(off.grep_rewrite("hub-cost", &bash("git grep -n x"), Some(&on)), None);
        let monitor = payload(json!({"tool_name": "Monitor", "tool_input": {"command": "git grep -n x"}}));
        assert_eq!(hints.grep_rewrite("hub-cost", &monitor, Some(&on)), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_longest_shape_wins_whatever_the_row_order() {
        let rows = vec!["cargo=any cargo".to_string(), "cargo run=a snippet".to_string()];
        let hints = PaHints::from_parts(&rows, &["hub-cost".into()], "");
        assert_eq!(hints.for_refusal("hub-cost", &bash("cargo run")), Some("a snippet"));
        assert_eq!(hints.for_refusal("hub-cost", &bash("cargo build")), Some("any cargo"));
    }
}
