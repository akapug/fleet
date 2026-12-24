//! The assistant tool's `pa` call a hook's answer names: fleet seats rarely reached for the configured pa call at the moment it would help, because no refusal ever named it.
//!
//! - a refusal of a hub-heavy call (`judge.pa_equivalent_rules`: hub-cost, hub-load-guard) names the pa call that does
//!   the same job off the hub, picked by the call's program from `judge.pa_equivalents` (`SHAPE=TEXT` rows; the longest
//!   shape that opens a command wins, and a built-in tool's row is its tool name);
//! - a brief-lines refusal that lacks ANGLES names `classbrief.pa_angle`, an ANGLES line whose third angle is a pa call
//!   (`angles.named` counts `pa: <call> <target>` as the angle `pa`).
//!
//! A steer at the end of the system prompt moved no seat off grep either, so the call is named at the moment of the
//! grep: a seat `pa_hint.grep_hint_seats` names has its admitted grep answered, in the same PreToolUse answer, with the
//! one pa call for that pattern ([`PaHints::grep_hint`]: `def NAME`, `refs NAME` or `grep 'PATTERN'`, its words read
//! by the rewrite's own walk), at most once per `pa_hint.grep_hint_every_s` per seat ([`GrepHintClock`]). A refused
//! call never carries it, and a failed test run carries the failure itself instead ([`test_failure`]).

use serde_json::{Map, Value};

mod red;
pub(crate) mod test_failure;
mod unfilter;
mod heard;
mod whose_red;

/// Process-wide heap census readings for `pa_hint` caches.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![heard::census()]
}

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

/// `pa_hint.grep_hint_seats` default: none — no seat's grep is hinted until a team names the seat.
pub fn default_grep_hint_seats() -> Vec<String> {
    Vec::new()
}

/// `pa_hint.grep_hint_every_s` default: a seat is hinted at most once in this many seconds, so a script of ten greps
/// hints once.
pub const DEFAULT_GREP_HINT_EVERY_S: u64 = 600;

/// The line that opens every grep hint, so a reader (and a test) tells it from the call's other notes.
pub const GREP_HINT_OPENS: &str = "[fleet pa]";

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
    /// `pa_hint.grep_hint_seats`: the seats whose admitted grep is answered with the pa call for its pattern
    /// ([`Self::grep_hint`]).
    pub grep_hint_seats: Vec<String>,
    /// `pa_hint.grep_hint_every_s`: the seconds a seat's hint keeps the next one away ([`GrepHintClock`]).
    pub grep_hint_every_s: u64,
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
            grep_hint_seats: default_grep_hint_seats(),
            grep_hint_every_s: DEFAULT_GREP_HINT_EVERY_S,
        }
    }

    /// Whether `seat` is one `pa_hint.grep_hint_seats` names.
    pub fn hints_seat(&self, seat: &str) -> bool {
        self.grep_hint_seats.iter().any(|s| s.eq_ignore_ascii_case(seat))
    }

    /// The one line naming the configured pa call for the first code search in a Bash call: `grep`, `egrep`,
    /// `fgrep`, `rg` or `git grep` over files (never a filter reading a pipe, a here-document or a grep given no
    /// path), its words read by the rewrite's own walk ([`read_search`]). The call is `def NAME` when the pattern names a
    /// definition, `refs NAME` for a bare identifier, else `grep 'PATTERN'`, which a call already run as the assistant
    /// grep (`rewrote`) is not told again. None when `assistant.command` is empty or no literal pattern is read.
    pub fn grep_hint(&self, payload: &Map<String, Value>, rewrote: bool) -> Option<String> {
        if self.assistant.is_empty()
            || self.assistant.iter().any(|w| w.is_empty() || !w.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b)))
        {
            return None;
        }
        if payload.get("tool_name").and_then(Value::as_str) != Some("Bash") {
            return None;
        }
        let command = payload.get("tool_input")?.get("command")?.as_str()?;
        if command.len() > MAX_HINT_COMMAND_BYTES || !(command.contains("grep") || command.contains("rg")) {
            return None;
        }
        let read = fleetd_infra::shell::read(command, None, &std::collections::BTreeMap::new(), 4);
        let pattern = read.commands.iter().find_map(searched)?;
        if pattern.is_empty() || pattern.len() > MAX_HINT_PATTERN_BYTES || pattern.contains('\n') {
            return None;
        }
        let tool = self.assistant.join(" ");
        Some(match named(pattern) {
            Named::Definition(name) => format!("{GREP_HINT_OPENS} for a definition: {tool} def {name}"),
            Named::Identifier(name) => format!("{GREP_HINT_OPENS} for a name's uses: {tool} refs {name}"),
            Named::Text if rewrote => return None,
            Named::Text => format!("{GREP_HINT_OPENS} for this search: {tool} grep '{}'", pattern.replace('\'', r"'\''")),
        })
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

/// The longest command the grep hint reads, and the longest pattern it names: past these it says nothing.
const MAX_HINT_COMMAND_BYTES: usize = 16 * 1024;
const MAX_HINT_PATTERN_BYTES: usize = 200;

/// The pattern of a command that searches files: `grep`, `egrep`, `fgrep`, `rg`, or `git` whose subcommand is `grep`
/// (past git's own options, as the tool mix reads it), when it reads no pipe or here-document and, for a grep, names a
/// path or walks one; None for a filter.
fn searched(c: &fleetd_infra::shell::Command) -> Option<&str> {
    if c.origin == "remote" || c.piped_from.is_some() || c.stdin_body.is_some() {
        return None;
    }
    let args = c.args();
    let (words, walks) = match c.program() {
        "grep" | "egrep" | "fgrep" => (args, false),
        "rg" => (args, true),
        "git" => {
            let texts: Vec<&str> = args.iter().map(|w| w.text.as_str()).collect();
            let at = crate::settle::record::git_sub_at(&texts)?;
            if args[..=at].iter().any(|w| w.dynamic) || texts[at] != "grep" {
                return None;
            }
            (&args[at + 1..], true)
        }
        _ => return None,
    };
    let search = read_search(words);
    (walks || search.recursive || search.operands > 0).then_some(search.pattern).flatten()
}

/// What a search pattern asks for, read for the hint: a definition by name, a bare identifier, or any other text.
#[derive(Debug, PartialEq, Eq)]
enum Named {
    Definition(String),
    Identifier(String),
    Text,
}

/// The keywords that open a definition in the languages the assistant reads.
const DEFINES: &[&str] = &["fn", "def", "struct", "class", "impl", "type", "macro_rules", "const", "enum", "trait", "func", "interface"];

/// Read with its whitespace classes (`\s`, `[[:space:]]`) as a space and its word boundaries (`\b`, `\<`, `\>`)
/// dropped, a pattern names a definition when a keyword ([`DEFINES`]) is followed, past whitespace (with `+` or `*`
/// after it, and `macro_rules`'s `!`), by a whole identifier: one the pattern ends after, or follows with a space, an
/// escape, `(`, `<`, `:`, `{`, `;` or `$`. A pattern that is one identifier, past `^` and `$`, names that
/// identifier. An alternation (`|`) is text: it asks for more than one thing.
fn named(pattern: &str) -> Named {
    if pattern.contains('|') {
        return Named::Text;
    }
    let is_ident = |t: &str| {
        t.len() >= 2
            && t.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    let plain = pattern
        .replace("[[:space:]]", " ")
        .replace("\\s", " ")
        .replace("\\b", "")
        .replace("\\<", "")
        .replace("\\>", "");
    let bare = plain.trim_start_matches('^').trim_end_matches('$');
    if is_ident(bare) && !DEFINES.contains(&bare) {
        return Named::Identifier(bare.to_owned());
    }
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = plain.as_bytes();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        while at < bytes.len() && word(bytes[at]) {
            at += 1;
        }
        if at > start {
            runs.push((start, at));
        } else {
            at += 1;
        }
    }
    for pair in runs.windows(2) {
        let ((ks, ke), (ns, ne)) = (pair[0], pair[1]);
        if !DEFINES.contains(&&plain[ks..ke]) || (ks > 0 && bytes[ks - 1] == b'\\') {
            continue;
        }
        let gap = &bytes[ke..ns];
        let spaced = gap.iter().any(|b| matches!(b, b' ' | b'\t'));
        if !spaced || !gap.iter().all(|b| matches!(b, b' ' | b'\t' | b'+' | b'*' | b'!')) {
            continue;
        }
        let name = &plain[ns..ne];
        if is_ident(name) && bytes.get(ne).is_none_or(|b| b" \\(<:{;$".contains(b)) {
            return Named::Definition(name.to_owned());
        }
    }
    Named::Text
}

/// When each named seat was last shown a grep hint (`pa_hint.grep_hint_every_s`). Kept in the resident's memory: only
/// seats `pa_hint.grep_hint_seats` names are entered, and a restart may show one hint more.
#[derive(Clone, Debug, Default)]
pub(crate) struct GrepHintClock(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, std::time::Instant>>>);

impl GrepHintClock {
    /// Whether `seat` may be hinted at `now`; a true answer starts its next window.
    pub(crate) fn take(&self, seat: &str, now: std::time::Instant, every: std::time::Duration) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let seat = seat.to_ascii_lowercase();
        if last.get(&seat).is_some_and(|at| now.saturating_duration_since(*at) < every) {
            return false;
        }
        last.insert(seat, now);
        true
    }
}

/// The configured assistant grep's own shape check over git grep's words after `grep`: true when the words carry a short
/// flag or a `--` (else the assistant grep reads them as its own search form) and every option is one it answers.
/// An option word the shell could change (an expansion or a glob) ends the options as the pattern would: both programs
/// read the same expanded words, so only whether the assistant grep answers them itself, never what is printed, rides on it.
fn answered_shape(words: &[fleetd_infra::shell::Word]) -> bool {
    read_search(words).answered
}

/// One reading of a search's words after its program (after `grep` for git grep): the one option walk both the rewrite
/// ([`answered_shape`]) and the grep hint ([`PaHints::grep_hint`]) read.
struct Search<'a> {
    /// The first `-e`/`--regexp` value, else the first operand; None when the shell could change it.
    pattern: Option<&'a str>,
    /// The words after the pattern operand (the paths searched), `--` aside.
    operands: usize,
    /// `-r`, `-R` or `--recursive`: a grep given no path walks the cwd rather than reading its stdin.
    recursive: bool,
    /// Whether the configured assistant grep answers the whole shape ([`answered_shape`]).
    answered: bool,
}

fn read_search(words: &[fleetd_infra::shell::Word]) -> Search<'_> {
    const FLAGS: &str = "nlciwvEGFhHaIqr";
    // The short options that take a value: those the assistant grep answers, then grep's and rg's others.
    const VALUED: &str = "eABC";
    const VALUED_ELSE: &str = "fmtTgjMdD";
    const LONG: &[&str] = &[
        "line-number", "count", "files-with-matches", "name-only", "ignore-case", "word-regexp", "invert-match",
        "extended-regexp", "basic-regexp", "fixed-strings", "text", "quiet", "recursive", "no-color",
    ];
    const LONG_VALUED_ELSE: &[&str] = &[
        "regexp", "file", "max-count", "type", "type-not", "glob", "iglob", "max-depth", "threads", "include", "exclude",
        "exclude-dir", "directories",
    ];
    let digits = |t: &str| !t.is_empty() && t.len() <= 9 && t.bytes().all(|b| b.is_ascii_digit());
    let literal = |w: &fleetd_infra::shell::Word| !w.dynamic && !w.glob;
    let mut out = Search { pattern: None, operands: 0, recursive: false, answered: true };
    let mut shaped = false;
    let mut patterns: Vec<&str> = Vec::new();
    let mut i = 0;
    'walk: while let Some(word) = words.get(i) {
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
            out.recursive |= name == "recursive";
            match name {
                _ if value.is_none() && LONG.contains(&name) => {}
                "color" if value == Some("never") => {}
                "after-context" | "before-context" | "context" | "regexp" => {
                    let value = match value {
                        Some(value) => value,
                        None => {
                            i += 1;
                            match words.get(i) {
                                Some(w) if literal(w) => w.text.as_str(),
                                _ => {
                                    out.answered = false;
                                    break 'walk;
                                }
                            }
                        }
                    };
                    if name == "regexp" {
                        out.answered = false;
                        patterns.push(value);
                    } else if !digits(value) {
                        out.answered = false;
                    }
                }
                _ => {
                    out.answered = false;
                    if value.is_none() && LONG_VALUED_ELSE.contains(&name) {
                        i += 1;
                    }
                }
            }
            i += 1;
            continue;
        }
        shaped = true;
        let cluster = &token[1..];
        for (at, c) in cluster.char_indices() {
            out.recursive |= matches!(c, 'r' | 'R');
            if FLAGS.contains(c) {
                continue;
            }
            if !VALUED.contains(c) && !VALUED_ELSE.contains(c) {
                out.answered = false;
                continue;
            }
            let rest = &cluster[at + 1..];
            let value = if rest.is_empty() {
                i += 1;
                match words.get(i) {
                    Some(w) if literal(w) => w.text.as_str(),
                    _ => {
                        out.answered = false;
                        break 'walk;
                    }
                }
            } else {
                rest
            };
            if c == 'e' {
                patterns.push(value);
            } else if VALUED_ELSE.contains(c) || !digits(value) {
                out.answered = false;
            }
            break;
        }
        i += 1;
    }
    if patterns.is_empty() {
        if words.get(i).is_some_and(|w| literal(w) && w.text == "--") {
            shaped = true;
            i += 1;
        }
        match words.get(i) {
            None => out.answered = false,
            Some(w) => out.pattern = literal(w).then_some(w.text.as_str()),
        }
        i += 1;
    } else {
        out.pattern = patterns.first().copied();
    }
    let rest = &words[i.min(words.len())..];
    out.operands = rest.iter().filter(|w| w.text != "--").count();
    out.answered &= shaped || rest.iter().any(|w| literal(w) && w.text == "--");
    out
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
        let shipped: Value = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))).unwrap();
        let default = |key: &str| shipped["keys"][key]["default"].clone();
        assert_eq!(default("judge.pa_equivalents"), json!(default_equivalents()));
        assert_eq!(default("judge.pa_equivalent_rules"), json!(DEFAULT_RULES));
        assert_eq!(default("classbrief.pa_angle"), json!(DEFAULT_ANGLE));
        assert_eq!(default("hub_cost.rewrite_grep_to_pa"), json!(DEFAULT_REWRITE_GREP));
        assert_eq!(default("pa_hint.grep_hint_seats"), json!(default_grep_hint_seats()));
        assert_eq!(default("pa_hint.grep_hint_every_s"), json!(DEFAULT_GREP_HINT_EVERY_S));
    }

    #[test]
    fn a_pattern_names_a_definition_an_identifier_or_text() {
        let def = |n: &str| Named::Definition(n.to_owned());
        let ident = |n: &str| Named::Identifier(n.to_owned());
        for (pattern, want) in [
            ("fn foo", def("foo")),
            ("pub fn parseAdmission", def("parseAdmission")),
            (r"fn\s+foo\(", def("foo")),
            ("macro_rules! alone", def("alone")),
            ("struct Settings {", def("Settings")),
            ("^def run_job(", def("run_job")),
            ("class Foo:", def("Foo")),
            ("impl Judge for", def("Judge")),
            ("type Result<", def("Result")),
            ("const MAX_BYTES:", def("MAX_BYTES")),
            ("[[:space:]]fn[[:space:]]foo$", def("foo")),
            ("parseAdmission", ident("parseAdmission")),
            (r"\bgrep_hint\b", ident("grep_hint")),
            ("^foo_bar$", ident("foo_bar")),
            ("fn foo|fn bar", Named::Text),
            (r"fn \w+_test", Named::Text),
            ("fn foo.*bar", Named::Text),
            ("fn_name", ident("fn_name")),
            ("fn", Named::Text),
            ("x", Named::Text),
            ("alone!(", Named::Text),
            ("TODO: fix", Named::Text),
        ] {
            assert_eq!(named(pattern), want, "{pattern}");
        }
    }

    #[test]
    fn the_grep_hint_reads_the_first_search_over_files() {
        let hints = configured();
        let hint = |c: &str| hints.grep_hint(&bash(c), false);
        assert_eq!(hint(r#"git grep -n "fn foo""#).as_deref(), Some("[fleet pa] for a definition: astool pa def foo"));
        assert_eq!(hint("git -C /r grep -n -e parseAdmission").as_deref(), Some("[fleet pa] for a name's uses: astool pa refs parseAdmission"));
        assert_eq!(hint("timeout 30 rg -n -t rust 'fn x_y' src").as_deref(), Some("[fleet pa] for a definition: astool pa def x_y"));
        assert_eq!(hint("grep -rn \"it's\" .").as_deref(), Some(r"[fleet pa] for this search: astool pa grep 'it'\''s'"));
        assert_eq!(hint("rg 'a|b' | head").as_deref(), Some("[fleet pa] for this search: astool pa grep 'a|b'"));
        assert_eq!(hint("ls; egrep -n needle f.rs").as_deref(), Some("[fleet pa] for a name's uses: astool pa refs needle"));
        // A filter reads its pipe or here-document, a bare grep its stdin; a pattern the shell could change says nothing.
        for command in [
            "cargo test 2>&1 | grep FAILED",
            "grep -c x <<EOF\nx\nEOF",
            "grep needle",
            r#"rg -n "$pat" src"#,
            "git log --grep fix",
            "git grep",
            "echo grep foo",
        ] {
            assert_eq!(hint(command), None, "{command}");
        }
        // A call already run as the assistant grep is not told to run it again; a definition still is.
        assert_eq!(hints.grep_hint(&bash("git grep -n 'a b'"), true), None);
        assert!(hints.grep_hint(&bash("git grep -n 'fn foo'"), true).is_some());
        let unconfigured = PaHints { assistant: Vec::new(), ..configured() };
        assert_eq!(unconfigured.grep_hint(&bash("git grep -n foo"), false), None);
        let grep_tool = payload(json!({"tool_name": "Grep", "tool_input": {"pattern": "foo"}}));
        assert_eq!(hints.grep_hint(&grep_tool, false), None);
    }

    #[test]
    fn the_clock_hints_a_seat_once_per_window() {
        let clock = GrepHintClock::default();
        let every = std::time::Duration::from_secs(600);
        let t0 = std::time::Instant::now();
        assert!(clock.take("Seat-A", t0, every));
        assert!(!clock.take("seat-a", t0 + std::time::Duration::from_secs(599), every));
        assert!(clock.take("seat-b", t0, every), "each seat has its own window");
        assert!(clock.take("seat-a", t0 + every, every));
        assert!(clock.take("seat-a", t0 + every, std::time::Duration::ZERO), "0 hints every grep");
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
