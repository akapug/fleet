
use super::start_args::{PERMISSION_FLAG, PERMISSION_KEY};
use fleetd_infra::role_traits::{Traits, KEY as TRAITS_KEY, PERMISSION};
use fleetd_infra::startmode::{self, BYPASS, DONT_ASK, FLEET};
use serde_json::{Map, Value};
use std::path::Path;

const SKIP_FLAG: &str = "--dangerously-skip-permissions";

pub const DONT_ASK_TURN_LINE: &str = "You run without permission questions: a command outside your list is refused and nobody is asked. Write ONE plain command with nothing in front of it, no variable, no `export` and no `cd`; for git that is `git add FILE`, then `git commit -m WHY`, in the folder you started in. Run tests with `fab test -- COMMAND`: the same command by itself is refused. `git push` is refused too: `fleet land enter`, once you have committed, brings your lane to main, or to the remote as a branch where people keep main. Say something in a room with `fleet chat post --room ROOM <<'EOF'`, your text on the next lines, `EOF` alone on the last one. Text that stands bare in a command is refused for its brackets and quotes, and so are backticks in double quotes: the form is refused there, not a right you lack. Text refused even so: save it with Write and post it with `--body-file FILE`. Read a job log with `fab job log` and save it with Write. Only the owner can lift this, by accepting Claude Code's page for your home.";

/// What the line says, and what the start answers when the home took the bypass away.
pub struct Mode {
    pub permission: String,
    /// The rules `--allowedTools` carries, for `dontAsk` alone; None: this start gets no list of fleet's. The rules of a
    /// project's browser come with the browser itself (`crate::projection::prepare`), so a start without it has none.
    pub allowed: Option<Vec<String>>,
    pub said: Option<String>,
}

/// The mode `words` name ahead of a literal `--`: the skip flag is `bypassPermissions` whatever stands beside it.
fn named(words: &[String]) -> Option<&str> {
    let words = &words[..words.iter().position(|w| w == "--").unwrap_or(words.len())];
    if words.iter().any(|w| w == SKIP_FLAG) { return Some(BYPASS); }
    words.iter().enumerate().rev().find_map(|(at, w)| match w.strip_prefix(PERMISSION_FLAG)? {
        "" => Some(words.get(at + 1).map_or("", String::as_str)),
        rest => rest.strip_prefix('='),
    })
}

/// `adopted` without its permission words, those after a literal `--` left alone.
fn strip(adopted: &mut Vec<String>) {
    let (mut value, mut literal) = (false, false);
    adopted.retain(|w| {
        literal |= w == "--";
        let is_value = std::mem::replace(&mut value, w == PERMISSION_FLAG) && !w.starts_with('-');
        literal || !(is_value || value || w == SKIP_FLAG || w == "--allow-dangerously-skip-permissions" || w.starts_with("--permission-mode="))
    });
}

/// The mode for one start. Replace an adopted mode when narrowing it or emitting `dontAsk` with its rules.
/// `home`: the config home it reads, None when that is not on this computer.
pub fn resolve(seat: &str, record: &Map<String, Value>, role: Option<&str>, settings: &Map<String, Value>, home: Option<&Path>, adopted: &mut Vec<String>, caller: &[String]) -> Result<Mode, String> {
    let words = |key: &str| -> Vec<String> { settings.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() };
    let fleet = settings.get(PERMISSION_KEY).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(BYPASS);
    let mut mode = Mode { permission: fleet.to_owned(), allowed: None, said: None };
    if named(caller).is_some() { return Ok(mode); }
    // The adopted words [`super::start_args::claude_args`] keeps; after any other spelling it says the fleet's word, which wins.
    let kept = adopted.iter().any(|w| w == PERMISSION_FLAG || w == SKIP_FLAG);
    let own = named(adopted).filter(|_| kept).unwrap_or(fleet).to_owned();
    let mut want = own.clone();
    let asked = Traits::new(&words(TRAITS_KEY), seat, role).get(PERMISSION);
    if asked.value != FLEET {
        if startmode::freedom(&asked.value) > startmode::freedom(fleet) {
            return Err(format!("{seat}: {TRAITS_KEY} gives it permission:{} ({}), more than the fleet's own {PERMISSION_KEY} {fleet}, and a trait only takes freedom away; no session was started", asked.value, asked.why));
        }
        if startmode::freedom(&asked.value) < startmode::freedom(&own) { want = asked.value; }
    }
    // A home that does not read is no proof that the page comes: that start is as it was.
    if let Some(home) = home.filter(|h| want == BYPASS && matches!(crate::home::bypass_page_accepted(h), Ok(false))) {
        want = DONT_ASK.to_owned();
        mode.said = Some(format!("it starts in permission mode {DONT_ASK}, not {BYPASS}: nobody has accepted Claude Code's bypass-permissions page in {}, and only a person may; {} lists what it may do", home.display(), startmode::TOOLS_KEY));
    }
    if want == DONT_ASK {
        let project = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        mode.allowed = Some(startmode::tools_for(&words(startmode::TOOLS_KEY), seat, project).map_err(|why| format!("{seat}: {why}; no session was started"))?);
    }
    // claude_args emits the rules immediately before the mode, only when it supplies that mode itself.
    if want != own || want == DONT_ASK { strip(adopted); }
    mode.permission = want;
    Ok(mode)
}
