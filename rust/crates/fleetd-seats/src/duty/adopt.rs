//! `fleet seat add <seat> --adopt-launch PATH`: a seat's gen 1 `launch.sh`, read ONCE into its record, so this tree
//! starts it with no gen 1 catalog and no gen 1 code (gen3 `fleetd/seats/adopt.py`, ported word for word).
//!
//! What a launch line may hold, and what each becomes. Anything else REFUSES by name, so no word is dropped silently:
//!   comments and the shebang                        nothing (`#`)
//!   `unset CLAUDE_CODE_CHILD_SESSION ...`           nothing: `harnesses.STRIPPED` unsets them
//!   the work-tmp stanza (if/fi, `_fleet_work_tmp`)   nothing: the workspace is computed per start
//!   `ANTHROPIC_AUTH_TOKEN=$(cat <dir>/token ...)`   nothing: the start reads the same 0600 file; another file refuses
//!   the guard preflight block                       nothing: the hooks are rendered at launch
//!   `exec python3 <owner> -- /bin/sh -c '<inner>' fleet-seat-harness "$@"`, whose inner is
//!     `exec env -u N ... K=V ... python3 [-I -B] <owner> --recipe-exec claude <args> "$@"`:
//!       each `-u N`   `launch_unset`
//!       each `K=V`    `launch_env` (a name the harness owns is computed per start, never adopted — the caller filters)
//!       the wall-hold `$(python3 -I <release>/fleet/seat_front.py route <file> <port> <path> <s>)` word   `front_route`
//!       `<args>`      `launch_args`, in order
//!
//! A file that is already fleet 0.1's own launcher (it execs `fleetc cli launch`) is refused as native: its record holds
//! its words already, so re-reading it would adopt the adopter.

use std::collections::BTreeMap;

/// What one launch line said, ready to land on the record. Empty fields are simply absent from the record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Launched {
    pub launch_env: BTreeMap<String, String>,
    pub launch_args: Vec<String>,
    pub launch_unset: Vec<String>,
    pub front_route: Option<String>,
    pub proxy_dir: Option<String>,
}

impl Launched {
    /// Gen3 `adopt.record`: retain unrelated facts and ignore empty launcher fields.
    pub(super) fn apply_to(self, held: &mut serde_json::Map<String, serde_json::Value>, origin: serde_json::Value) {
        use serde_json::{json, Value};
        for key in ["backend", "attempt", "pane_key", "source", "error", "v", "updated"] {
            held.remove(key);
        }
        if held.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_NATIVE)
            && held.get("model").and_then(Value::as_str).is_none_or(str::is_empty)
        {
            if let Some(model) = crate::recipe::launch_model(&self.launch_args) {
                held.insert("model".into(), model.into());
                held.insert("model_source".into(), "adopted-launch".into());
            }
        }
        if held.get("room").and_then(Value::as_str).is_none_or(str::is_empty) {
            if let Some(room) = self.launch_env.get("FLEET_CHAT_ROOM").filter(|s| !s.is_empty()) {
                held.insert("room".into(), json!(room));
            }
        }
        if !self.launch_env.is_empty() { held.insert("launch_env".into(), json!(self.launch_env)); }
        if !self.launch_args.is_empty() { held.insert("launch_args".into(), json!(self.launch_args)); }
        if !self.launch_unset.is_empty() { held.insert("launch_unset".into(), json!(self.launch_unset)); }
        if let Some(route) = self.front_route { held.insert("front_route".into(), route.into()); }
        if let Some(dir) = self.proxy_dir { held.insert("proxy_dir".into(), dir.into()); }
        held.insert("adopted_from".into(), origin);
    }
}

/// Why a launch file would not be adopted, named at the first word the reader cannot carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unparsed(pub String);

/// Whether the text is already fleet 0.1's own launcher (gen3 `NATIVE`): such a file is adopted already.
fn is_native(text: &str) -> bool {
    text.contains("/bin/fleetc cli launch --from-launcher --seat ")
}

/// `true` when `word` is an owner path: it ends in `/seat_launch_owner.py` (gen3 `OWNER`).
fn is_owner(word: &str) -> bool {
    word.ends_with("/seat_launch_owner.py")
}

/// Remove only the matched substitution (gen3 `WALLHOLD`), leaving any following quote for the word splitter.
fn wallhold(line: &str) -> Result<(Option<String>, String), Unparsed> {
    const PREFIX: &str = " $(python3 -I ";
    let mut found = line.match_indices(PREFIX).filter_map(|(start, _)| {
        let mut fields = line[start + PREFIX.len()..].splitn(6, ' ');
        let release = fields.next()?.strip_suffix("/seat_front.py")?;
        if fields.next()? != "route" { return None; }
        let (route, port, path, tail) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
        if [release, route, port, path].iter().any(|s| s.is_empty() || s.contains(char::is_whitespace))
            || !port.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let span = tail.split(char::is_whitespace).next()?;
        let close = span.rfind(')').filter(|&i| i > 0)?;
        Some((route, start..line.len() - tail.len() + close + 1))
    });
    let Some((route, range)) = found.next() else { return Ok((None, line.to_owned())) };
    let count = 1 + found.count();
    if count > 1 {
        return Err(Unparsed(format!("it names {count} wall-hold fronts")));
    }
    let mut stripped = line.to_owned();
    stripped.replace_range(range, "");
    Ok((Some(route.to_owned()), stripped))
}

/// Both layers of the launcher use the recipe's `shlex.split` equivalent.
pub fn split_words(line: &str) -> Result<Vec<String>, Unparsed> {
    crate::recipe::split_words(line).map_err(Unparsed)
}

/// `K=V` with a shell name on the left (gen3 `ENV_WORD`), `None` when `word` is not one.
fn env_word(word: &str) -> Option<(String, String)> {
    let (name, value) = word.split_once('=')?;
    let mut ch = name.chars();
    let first = ch.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') { return None; }
    if !ch.all(|c| c.is_ascii_alphanumeric() || c == '_') { return None; }
    Some((name.to_owned(), value.to_owned()))
}

/// Read one gen 1 `launch.sh`'s text (gen3 `from_launch_sh`), or the word that refused it. `directory` is the seat's own:
/// a token line reading another folder's token names a proxy directory.
pub fn from_launch_sh(text: &str, directory: Option<&std::path::Path>) -> Result<Launched, Unparsed> {
    if is_native(text) {
        return Err(Unparsed("this launcher is fleet 0.1's already (it execs `fleetc cli launch`); its seat's record holds its words".into()));
    }
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let lines: Vec<&str> = if lines.first().is_some_and(|l| l.starts_with("#!")) { lines[1..].to_vec() } else { lines.to_vec() };
    let execs: Vec<&&str> = lines.iter().filter(|l| l.starts_with("exec python3 ")).collect();
    let Some(last) = lines.last() else {
        return Err(Unparsed("it has no lines".into()));
    };
    if execs.len() != 1 || *last != *execs[0] {
        return Err(Unparsed(format!("it has {} launch-owner exec line(s), and the last line is not one", execs.len())));
    }
    let mut proxy_dir: Option<String> = None;
    for line in &lines[..lines.len() - 1] {
        if let Some(token) = token_line(line) {
            if token.rsplit('/').next() != Some("token") {
                return Err(Unparsed("its bearer is not read from a proxy's token file".into()));
            }
            if let Some(dir) = directory.filter(|p| !p.as_os_str().is_empty()) {
                let parent = std::path::Path::new(token).parent();
                if parent.map(|p| real(p) != real(dir)).unwrap_or(false) {
                    proxy_dir = parent.map(|p| p.to_string_lossy().into_owned());
                }
            }
            continue;
        }
        if !dropped(line) {
            let head: String = line.chars().take(120).collect();
            return Err(Unparsed(format!("line {head:?} does not match a recognized launcher script format")));
        }
    }
    let (route, exec_line) = wallhold(execs[0])?;
    let outer = split_words(&exec_line)?;
    if outer.len() != 9
        || outer[0] != "exec"
        || outer[1] != "python3"
        || !is_owner(&outer[2])
        || outer[3..6] != ["--", "/bin/sh", "-c"]
        || outer[7..] != ["fleet-seat-harness", "$@"]
    {
        return Err(Unparsed("its exec line is not `exec python3 <owner> -- /bin/sh -c '<line>' fleet-seat-harness \"$@\"`".into()));
    }
    let inner = split_words(&outer[6])?;
    if inner.first().map(String::as_str) != Some("exec") || inner.get(1).is_none_or(|w| w != "env") {
        return Err(Unparsed("its inner line does not start `exec env`".into()));
    }
    let (mut at, mut unset) = (2usize, Vec::new());
    while inner.get(at).map(String::as_str) == Some("-u") {
        let Some(name) = inner.get(at + 1) else { return Err(Unparsed("a dangling -u".into())) };
        unset.push(name.clone());
        at += 2;
    }
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    while let Some(word) = inner.get(at) {
        let Some((name, value)) = env_word(word) else { break };
        if env.contains_key(&name) {
            return Err(Unparsed(format!("it sets {name} twice")));
        }
        env.insert(name, value);
        at += 1;
    }
    let mut rest = &inner[at.min(inner.len())..];
    if rest.first().map(String::as_str) != Some("python3") {
        return Err(Unparsed(format!("after its env words comes {:?}, not the inner owner", rest.first().cloned().unwrap_or_default())));
    }
    rest = &rest[1..];
    while matches!(rest.first().map(String::as_str), Some("-I" | "-B")) {
        rest = &rest[1..];
    }
    if rest.first().map(|w| is_owner(w)) != Some(true) || rest.get(1..3) != Some(&["--recipe-exec".to_owned(), "claude".to_owned()][..]) {
        return Err(Unparsed("its inner owner is not `<owner> --recipe-exec claude`".into()));
    }
    let mut args = &rest[3.min(rest.len())..];
    if args.last().map(String::as_str) != Some("$@") || args[..args.len().saturating_sub(1)].iter().any(|w| w == "$@") {
        return Err(Unparsed("its claude words do not end with the caller's \"$@\" alone".into()));
    }
    args = &args[..args.len().saturating_sub(1)];
    for word in args {
        if word.contains('$') || word.contains('`') {
            let head: String = word.chars().take(80).collect();
            return Err(Unparsed(format!("claude word {head:?} expands in the shell")));
        }
    }
    for (name, value) in &env {
        if value.contains("$(") || value.contains('`') {
            return Err(Unparsed(format!("{name}'s value expands in the shell")));
        }
    }
    Ok(Launched { launch_env: env, launch_args: args.to_vec(), launch_unset: unset, front_route: route, proxy_dir })
}

/// The token line's file, when `line` is `ANTHROPIC_AUTH_TOKEN=$(cat <file> 2>/dev/null); export ANTHROPIC_AUTH_TOKEN;?`
/// (gen3 `TOKEN`).
fn token_line(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("ANTHROPIC_AUTH_TOKEN=$(cat ")?;
    let (file, tail) = rest.split_once(" 2>/dev/null); export ANTHROPIC_AUTH_TOKEN")?;
    (!file.is_empty() && !file.contains(char::is_whitespace) && matches!(tail, ";" | "")).then_some(file)
}

/// `realpath` (gen3 `os.path.realpath`) for the token's directory comparison; a path that does not resolve is itself.
fn real(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `line` is one of the shapes gen 1's renderer wrote around the exec, each dropped (gen3 `DROPPED`).
fn dropped(line: &str) -> bool {
    if line.starts_with('#') { return true; }
    if let Some(rest) = line.strip_prefix("unset ") {
        // gen3's shape is `unset (CLAUDE_CODE_[A-Z_]+ ?)+`: EVERY name is a CLAUDE_CODE_ constant, at least one.
        let names: Vec<&str> = rest.split_whitespace().collect();
        let all_claude = !names.is_empty()
            && names.iter().all(|w| {
                w.strip_prefix("CLAUDE_CODE_").is_some_and(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
            });
        if all_claude { return true; }
    }
    const EXACT: &[&str] = &[
        "if [ -z \"${TMPDIR:-}\" ] || [ -z \"${CLAUDE_CODE_TMPDIR:-}\" ]; then",
        "[ -n \"${FLEET_WORK_TMP:-}\" ] && mkdir -p \"$_fleet_work_tmp\" 2>/dev/null",
        "if mkdir -p \"$_fleet_work_tmp\" 2>/dev/null && [ -w \"$_fleet_work_tmp\" ]; then",
        "if [ -n \"$_fleet_work_tmp\" ] && [ -d \"$_fleet_work_tmp\" ] && [ -w \"$_fleet_work_tmp\" ]; then",
        "[ -z \"${TMPDIR:-}\" ] && TMPDIR=\"$_fleet_work_tmp\" && export TMPDIR",
        "[ -z \"${CLAUDE_CODE_TMPDIR:-}\" ] && CLAUDE_CODE_TMPDIR=\"$_fleet_work_tmp\" && export CLAUDE_CODE_TMPDIR",
        "fi",
        "exit 1",
        "echo \"fleet seat: REFUSED - the guard preflight did not pass; no session was started.\" >&2",
    ];
    if EXACT.contains(&line) { return true; }
    if let Some(value) = line.strip_prefix("_fleet_work_tmp=") {
        return !value.is_empty() && !value.contains(char::is_whitespace);
    }
    if let Some(rest) = line.strip_prefix("if ! FLEET_HOME=") {
        // `if ! FLEET_HOME=<dir> <word>{1,2} [--old-entry <path> --] hooks preflight --config-dir <dir>; then`
        let Some((prefix, dir)) = rest.strip_suffix("; then").and_then(|s| s.split_once(" hooks preflight --config-dir ")) else { return false };
        let words: Vec<_> = prefix.split(' ').collect();
        let word = |s: &str| !s.is_empty() && !s.contains(char::is_whitespace);
        return word(dir) && words.iter().all(|s| word(s)) && matches!(words.as_slice(),
            [_, _] | [_, _, _] | [_, _, "--old-entry", _, "--"] | [_, _, _, "--old-entry", _, "--"]);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXEC: &str = concat!(
        r#"exec python3 /r/seat_launch_owner.py -- /bin/sh -c 'exec env -u OLD -u OTHER "#,
        r#"LABEL="café 東京" EMPTY= python3 -I -B /r/seat_launch_owner.py --recipe-exec claude "#,
        r#"--title "say \"héllo\"" "" one\ word "$@"' fleet-seat-harness "$@""#,
    );
    const ROUTE: &str = " $(python3 -I /r/fleet/seat_front.py route /s/東京/front.route 8123 /v1 5)";

    #[test]
    fn ordinary_launch_preserves_env_and_argv() {
        let got = from_launch_sh(EXEC, None).unwrap();
        assert_eq!(got.launch_unset, ["OLD", "OTHER"]);
        assert_eq!(got.launch_env, BTreeMap::from([
            ("LABEL".into(), "café 東京".into()), ("EMPTY".into(), String::new()),
        ]));
        assert_eq!(got.launch_args, ["--title", "say \"héllo\"", "", "one word"]);
        assert_eq!(got.front_route, None);
    }

    #[test]
    fn route_keeps_quotes_and_adjacent_words() {
        let mut expected = from_launch_sh(EXEC, None).unwrap();
        expected.front_route = Some("/s/東京/front.route".into());
        for text in [
            EXEC.replace("東京", &format!("東京{ROUTE}")),
            EXEC.replace(" EMPTY=", &format!("{ROUTE} EMPTY=")),
            format!("{EXEC}{ROUTE}"),
        ] {
            assert_eq!(from_launch_sh(&text, None).unwrap(), expected);
        }
    }

    #[test]
    fn malformed_or_duplicate_route_refuses() {
        let bad = ROUTE.replace("8123", "port");
        assert!(from_launch_sh(&format!("{EXEC}{bad}"), None).is_err());
        assert_eq!(from_launch_sh(&format!("{EXEC}{ROUTE}{ROUTE}"), None),
                   Err(Unparsed("it names 2 wall-hold fronts".into())));
    }

    #[test]
    fn only_rendered_preludes_are_dropped() {
        let check = "if ! FLEET_HOME=/fixture/root /bin/run --old-entry /old -- hooks preflight --config-dir /cfg; then";
        let line = "ANTHROPIC_AUTH_TOKEN=$(cat /fixture/proxy/token 2>/dev/null); export ANTHROPIC_AUTH_TOKEN;";
        let text = format!("{check}\n{line}\n{EXEC}");
        let parse = |s: &str| from_launch_sh(s, Some(std::path::Path::new("/fixture/seat")));
        assert_eq!(parse(&text).unwrap().proxy_dir.as_deref(), Some("/fixture/proxy"));
        assert!(parse(&text.replace("--old-entry", "--other")).is_err());
        assert!(parse(&text.replace("/cfg;", "/cfg extra;")).is_err());
        assert!(parse(&text.replace("/proxy/", "/two words/")).is_err());
        assert!(parse(&text.replace("TOKEN;", "TOKEN;;")).is_err());
    }

    #[test]
    fn work_tmp_accepts_only_rendered_forms() {
        let mkdir = r#"if mkdir -p "$_fleet_work_tmp" 2>/dev/null && [ -w "$_fleet_work_tmp" ]; then"#;
        let prepare = r#"[ -n "${FLEET_WORK_TMP:-}" ] && mkdir -p "$_fleet_work_tmp" 2>/dev/null"#;
        let check = r#"if [ -n "$_fleet_work_tmp" ] && [ -d "$_fleet_work_tmp" ] && [ -w "$_fleet_work_tmp" ]; then"#;
        let expected = from_launch_sh(EXEC, None).unwrap();
        for condition in [mkdir.to_owned(), format!("{prepare}\n{check}")] {
            let text = format!(r#"if [ -z "${{TMPDIR:-}}" ] || [ -z "${{CLAUDE_CODE_TMPDIR:-}}" ]; then
  _fleet_work_tmp="${{FLEET_WORK_TMP:-/work/tmp}}"
  {condition}
    [ -z "${{TMPDIR:-}}" ] && TMPDIR="$_fleet_work_tmp" && export TMPDIR
    [ -z "${{CLAUDE_CODE_TMPDIR:-}}" ] && CLAUDE_CODE_TMPDIR="$_fleet_work_tmp" && export CLAUDE_CODE_TMPDIR
  fi
fi
{EXEC}"#);
            assert_eq!(from_launch_sh(&text, None).unwrap(), expected);
        }
        for bad in [format!("if {prepare}"), mkdir.replace("];", "]);"), format!("{check} extra"), "_fleet_work_tmp=".into()] {
            assert!(from_launch_sh(&format!("{bad}\n{EXEC}"), None).is_err());
        }
    }
}
