//! `_claude_args` (`harnesses.py:1472`): `[exe, the record's adopted launch words, the permission mode, the model,
//! --name, --resume, the caller's words]`. `--name` is gen5's own word (see [`NAME_FLAGS`]).
//!
//! An adopted gen 1 line keeps its own words in its own order (`--disallowedTools` is variadic, so it stays ahead
//! of any option), and everything after a literal `--` is kept verbatim at the very end. A permission word or a
//! model the line already carries is not said twice: the caller's `--model` wins, then the model the seat starts on,
//! then the record's own, then its family's, each REPLACING an adopted one. A resume names its session, so an
//! adopted `--continue`/`-c` is dropped (it would be a second, contradicting choice).

use crate::recipe::Settings;
use std::collections::BTreeMap;

/// The permission flag and the setting that gives its value (`PERMISSION_FLAG`, `PERMISSION_KEY`).
pub const PERMISSION_FLAG: &str = "--permission-mode";
pub const PERMISSION_KEY: &str = "seat.launch_permission_mode";
/// The per-seat opt-out from `seat.start_model`, as `<seat>=<model>` words (`harnesses.py:1500 OPTOUT_KEY`): a seat
/// named here starts on the model its word names, read by seat name and never from the record.
pub const OPTOUT_KEY: &str = "seat.model_optouts";
/// Claude Code's word for the name a session shows in its prompt box, its resume picker and its terminal title. Without
/// one it shows a title it made from the session's first message, which after a compaction is fleet's own carry text
/// (owner 12-16). Said on every start: a resume that names the session replaces the title its transcript holds.
pub const NAME_FLAGS: [&str; 2] = ["--name", "-n"];
/// The adopted words a resume contradicts (`CONTINUE_WORDS`).
pub const CONTINUE_WORDS: [&str; 2] = ["--continue", "-c"];

/// The name `words` give their session (empty when the flag carries none), or None.
pub fn named(words: &[String]) -> Option<&str> {
    words.iter().enumerate().find_map(|(at, word)| match word.strip_prefix("--name=") {
        Some(name) => Some(name),
        None => NAME_FLAGS.contains(&word.as_str()).then(|| words.get(at + 1).map_or("", String::as_str)),
    })
}

/// The inputs of one args build, each already read by its own rule.
pub struct Args {
    /// `record.claude_exe`, else the box default (`seats.claude_exe`).
    pub exe: String,
    /// `record.launch_args`: an adopted gen 1 line.
    pub adopted: Vec<String>,
    /// The permission mode to say when the line says none.
    pub permission: String,
    /// The model chosen by the caller / start_model / record / family chain (None when none applies).
    pub chosen: Option<String>,
    /// The name the session shows: the title the seat's pane carries. A line or a caller that names one keeps its own.
    pub name: String,
    /// The session to resume.
    pub resume: Option<String>,
    /// The caller's own words.
    pub extra: Vec<String>,
}

/// The argv, in gen3's order.
pub fn claude_args(args: Args) -> Vec<String> {
    let Args { exe, adopted, permission, chosen, name, resume, extra } = args;
    let mut adopted = adopted;
    let mut extra = extra;
    let mut literal: Vec<String> = Vec::new();
    if let Some(at) = adopted.iter().position(|w| w == "--") {
        literal = adopted.split_off(at);
        adopted.pop(); // the `--` itself moves to the front of the literal tail
    }
    if resume.is_some() {
        adopted.retain(|w| !CONTINUE_WORDS.contains(&w.as_str()));
    }
    if adopted.last().is_some_and(|w| w == "--model") {
        // gen3 2efac816a486 (task/13299): a bare trailing --model has no value; drop it before model
        // selection so it never consumes the next generated launch flag (--permission-mode / --resume).
        adopted.pop();
    }
    let mut chosen = chosen;
    if let Some(model) = &chosen {
        if adopted.len() > 1 && adopted[..adopted.len() - 1].contains(&"--model".to_owned()) {
            let at = adopted.iter().position(|w| w == "--model").unwrap_or(0);
            adopted[at + 1] = model.clone();
            chosen = None;
        } else if let Some(at) = adopted.iter().position(|w| w.starts_with("--model=")) {
            adopted[at] = format!("--model={model}");
            chosen = None;
        }
    }
    let mut words: Vec<String> = std::iter::once(exe).chain(adopted.iter().cloned()).collect();
    let mut said: Vec<String> = adopted.iter().cloned().chain(extra.iter().cloned()).collect();
    if !said.iter().any(|w| w == PERMISSION_FLAG || w == "--dangerously-skip-permissions") {
        words.extend([PERMISSION_FLAG.to_owned(), permission]);
    }
    if let Some(model) = chosen {
        if !said.contains(&"--model".to_owned()) {
            words.extend(["--model".to_owned(), model]);
        }
    }
    if named(&said).is_none() {
        words.extend([NAME_FLAGS[0].to_owned(), name]);
    }
    said.push("--model".to_owned());
    if let Some(resume) = resume {
        if !extra.contains(&"--resume".to_owned()) {
            words.extend(["--resume".to_owned(), resume]);
        }
    }
    words.append(&mut extra);
    words.extend(literal);
    words
}

/// The model `seat.model_optouts` names for this record's seat (`opted_out`, `harnesses.py:1582`), else None: the
/// words read by seat name, the first word that names it with a model wins, and a home that would not read is no
/// opt-out (`_start_words` catches `(KeyError, LookupError, TypeError)`). Its one caller has already refused a seat whose
/// family names its own model, which an opt-out never overrides.
fn opted_out(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Option<String> {
    let seat = record.get("seat").and_then(serde_json::Value::as_str).unwrap_or_default();
    let words = crate::recipe::words_from(settings, OPTOUT_KEY, false).unwrap_or_default();
    words.into_iter().find_map(|word| {
        let (name, model) = word.split_once('=')?;
        (!name.trim().is_empty() && name.trim() == seat && !model.trim().is_empty())
            .then(|| model.trim().to_owned())
    })
}

/// The model a Claude seat STARTS on (`start_model`, owner rule 11-26 16:40Z), else None: this seat's `seat.model_optouts`
/// word, then the one model its name maps to (`seat.models_by_name`; a name with two names none), then
/// `seat.start_model`. The record's `model` is what a launch last wrote, so it never chooses: an in-pane switch would come
/// back on its own at the next resume. A seat that is no Claude seat has none, and neither has a claude-proxy seat unless
/// its family says `claude` and names no model of its own: no family is no evidence of an Anthropic account.
pub fn start_model(
    record: &serde_json::Map<String, serde_json::Value>,
    settings: &dyn Settings,
) -> Option<String> {
    if !super::claude_harness(record) {
        return None;
    }
    let text = |key: &str| record.get(key).and_then(serde_json::Value::as_str);
    if text("harness") == Some(crate::recipe::CLAUDE_PROXY) {
        let oauth = crate::recipe::words_from(settings, super::start_env::OAUTH_KEY, false).unwrap_or_default();
        if text("family") != Some("claude") || super::start_env::family_model_in(record, &oauth).is_some() {
            return None;
        }
    }
    if let Some(opted) = opted_out(record, settings) {
        return Some(opted);
    }
    // A name table that does not read binds no model here; the start's own guard (`named_model_guard`) refuses on it.
    if let [named] = crate::recipe::named(settings, record).unwrap_or_default().as_slice() {
        return Some(named.clone());
    }
    let start = settings.setting("seat.start_model").text()?;
    let start = start.trim();
    (!start.is_empty()).then(|| same_tier_variant(settings, text("model"), start))
}

/// `start` with the recorded model's window suffix when both are one tier (`_same_tier_variant`, the 11-10 class): the
/// suffix is a 1M window against the bare id's 200k, so dropping it would shrink the seat's window on every relaunch.
fn same_tier_variant(settings: &dyn Settings, recorded: Option<&str>, start: &str) -> String {
    let suffix = settings.setting(crate::recipe::MODEL_WINDOW_SUFFIX_KEY).text().unwrap_or_default();
    let tiers = crate::recipe::words_from(settings, super::model::TIERS_KEY, false).unwrap_or_default();
    let tier = |model: &str| super::model::tier(&tiers, model);
    let wide = !suffix.is_empty() && !start.ends_with(&suffix)
        && recorded.is_some_and(|r| r.ends_with(&suffix) && tier(r).is_some() && tier(r) == tier(start));
    if wide { format!("{start}{suffix}") } else { start.to_owned() }
}

/// The model a start's line names (`_claude_args`' `chosen`): the caller's own, then [`start_model`], then the record's (a
/// proxy seat `start_model` does not cover, whose record is where `fleet seat model` puts its model), then its family's,
/// so a codex seat whose adopted line spelled an old model starts on the one its family names now.
pub fn chosen_model(
    caller: Option<&str>,
    record: &serde_json::Map<String, serde_json::Value>,
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let own = |m: Option<&str>| m.filter(|s| !s.is_empty()).map(str::to_owned);
    own(caller)
        .or_else(|| start_model(record, settings))
        .or_else(|| own(record.get("model").and_then(serde_json::Value::as_str)))
        .or_else(|| super::start_env::family_model(record, settings))
}

/// An env map for a test (kept so the module's types are usable without the rest of the start).
pub type Env = BTreeMap<String, String>;
