
use crate::recipe::Settings;
use std::collections::BTreeMap;

/// The permission flag and the setting that gives its value (`PERMISSION_FLAG`, `PERMISSION_KEY`).
pub const PERMISSION_FLAG: &str = "--permission-mode";
pub const PERMISSION_KEY: &str = "seat.launch_permission_mode";
/// Claude Code's flag for the tool rules it does not ask about, in both its spellings.
pub(crate) const ALLOW_FLAGS: [&str; 2] = ["--allowedTools", "--allowed-tools"];
/// The effort launch flag (`claude --effort <level>`): sets the session's initial effort level without writing
/// `settings.json` and without blocking interactive `/effort` (unlike `CLAUDE_CODE_EFFORT_LEVEL`).
pub const EFFORT_FLAG: &str = "--effort";
pub const OPTOUT_KEY: &str = "seat.model_optouts";
pub const NAME_FLAGS: [&str; 2] = ["--name", "-n"];
/// The adopted words a resume contradicts (`CONTINUE_WORDS`).
pub const CONTINUE_WORDS: [&str; 2] = ["--continue", "-c"];

/// The effort level `words` carry (`--effort LEVEL` or `--effort=LEVEL`), or None.
pub fn effort_word(words: &[String]) -> Option<&str> {
    let eq = format!("{EFFORT_FLAG}=");
    words.iter().enumerate().find_map(|(at, word)| {
        if word == EFFORT_FLAG {
            words.get(at + 1).map(String::as_str).filter(|v| !v.is_empty() && !v.starts_with('-'))
        } else {
            word.strip_prefix(eq.as_str()).filter(|v| !v.is_empty())
        }
    })
}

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
    pub adopted: Vec<String>,
    /// The permission mode to say when the line says none.
    pub permission: String,
    /// The tool rules a line in `dontAsk` allows (`seat.dont_ask_tools`), said with the mode; empty for any other mode.
    pub allowed: Vec<String>,
    /// The model chosen by the caller / start_model / record / family chain (None when none applies).
    pub chosen: Option<String>,
    /// The `--effort` level to pass (caller `--effort`, record `effort`, or `seats.role_traits` `effort` trait).
    pub effort: Option<String>,
    /// True when the caller explicitly passed `--effort`: replaces an adopted `--effort` in `launch_args`.
    /// False keeps any `--effort` already carried by `adopted` or `extra`.
    pub replace_effort: bool,
    /// The name the session shows: the title the seat's pane carries. A line or a caller that names one keeps its own.
    pub name: String,
    /// The session to resume.
    pub resume: Option<String>,
    /// The caller's own words.
    pub extra: Vec<String>,
}

/// Whether [`claude_args`] writes the rule list itself: the line and the caller name no mode and no list of their own.
pub fn own_rules(adopted: &[String], extra: &[String]) -> bool {
    !adopted.iter().take_while(|w| *w != "--").chain(extra).any(|w| {
        w == PERMISSION_FLAG || w == "--dangerously-skip-permissions" || ALLOW_FLAGS.iter().any(|f| w.strip_prefix(f).is_some_and(|r| r.is_empty() || r.starts_with('=')))
    })
}

pub fn claude_args(args: Args) -> Vec<String> {
    let Args { exe, adopted, permission, allowed, chosen, effort, replace_effort, name, resume, extra } = args;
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
    if adopted.last().is_some_and(|w| w == "--model" || w == EFFORT_FLAG) {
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
    let mut effort = effort;
    if replace_effort {
        if let Some(level) = &effort {
            let eq = format!("{EFFORT_FLAG}=");
            if adopted.len() > 1 && adopted[..adopted.len() - 1].contains(&EFFORT_FLAG.to_owned()) {
                let at = adopted.iter().position(|w| w == EFFORT_FLAG).unwrap_or(0);
                adopted[at + 1] = level.clone();
                effort = None;
            } else if let Some(at) = adopted.iter().position(|w| w.starts_with(eq.as_str())) {
                adopted[at] = format!("{EFFORT_FLAG}={level}");
                effort = None;
            }
        }
    }
    let mut words: Vec<String> = std::iter::once(exe).chain(adopted.iter().cloned()).collect();
    let mut said: Vec<String> = adopted.iter().cloned().chain(extra.iter().cloned()).collect();
    if !said.iter().any(|w| w == PERMISSION_FLAG || w == "--dangerously-skip-permissions") {
        // It takes every word up to the next flag, so the mode follows it, never the first message. A line's own list stands.
        if !allowed.is_empty() && own_rules(&adopted, &extra) {
            words.push(ALLOW_FLAGS[0].to_owned());
            words.extend(allowed);
        }
        words.extend([PERMISSION_FLAG.to_owned(), permission]);
    }
    if let Some(model) = chosen {
        if !said.contains(&"--model".to_owned()) {
            words.extend(["--model".to_owned(), model]);
        }
    }
    if let Some(level) = effort {
        let eq = format!("{EFFORT_FLAG}=");
        if !said.iter().any(|w| w == EFFORT_FLAG || w.starts_with(eq.as_str())) {
            words.extend([EFFORT_FLAG.to_owned(), level]);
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

fn opted_out(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Option<String> {
    let seat = record.get("seat").and_then(serde_json::Value::as_str).unwrap_or_default();
    let words = crate::recipe::words_from(settings, OPTOUT_KEY, false).unwrap_or_default();
    words.into_iter().find_map(|word| {
        let (name, model) = word.split_once('=')?;
        (!name.trim().is_empty() && name.trim() == seat && !model.trim().is_empty())
            .then(|| model.trim().to_owned())
    })
}

/// `model_source` of a model named at enrolment (`fleet seat add --model M`): the operator's choice for this seat.
pub const ENROLLED_MODEL: &str = "add";

/// `model_chosen_by` of a launch record an interactive `/model` in the seat's own pane wrote (model.rs
/// `record_live_selection`): an echo of a switch, never a choice a start reads.
pub const CHOSEN_INTERACTIVELY: &str = "interactive";

/// The model `fleet seat model <seat> <model>` chose for this seat, else None: a launch record (`model_source:
/// launch`) the verb stamped `model_chosen_at`, whose chooser is not [`CHOSEN_INTERACTIVELY`]. The verb's answer
/// says "relaunch, rehome and wake resume on it", and it is refused to any caller but the seat, its lead or a
/// `seats.manage` holder, so it is a choice like an enrolment's. A record with no `model_chosen_at` is no such
/// choice.
pub(super) fn verb_chosen(record: &serde_json::Map<String, serde_json::Value>) -> Option<&str> {
    let text = |key: &str| record.get(key).and_then(serde_json::Value::as_str);
    let stamped = record.get("model_chosen_at").is_some_and(|v| !v.is_null());
    (text("model_source") == Some("launch") && stamped && text("model_chosen_by") != Some(CHOSEN_INTERACTIVELY))
        .then(|| text("model"))
        .flatten()
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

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
    } else if crate::proxytriple::direct_endpoint(record).is_some() && text("family") != Some("claude") {
        return None;
    }
    if let Some(opted) = opted_out(record, settings) {
        return Some(opted);
    }
    if let Some(chosen) = verb_chosen(record) {
        return Some(chosen.to_owned());
    }
    if text("model_source") == Some(ENROLLED_MODEL) {
        if let Some(enrolled) = text("model").map(str::trim).filter(|m| !m.is_empty()) {
            return Some(enrolled.to_owned());
        }
    }
    // A name table that does not read binds no model here; the start's own guard (`named_model_guard`) refuses on it.
    if let [named] = crate::recipe::named(settings, record).unwrap_or_default().as_slice() {
        return Some(named.clone());
    }
    let start = settings.setting("seat.start_model").text()?;
    let start = start.trim();
    if start.is_empty() {
        return None;
    }
    // The setting may name a tier (`opus`): the one list `seat.model_tier_models` gives its current exact id, so a
    // shipped word follows the tier mapping instead of freezing one model id.
    let tier_models = crate::recipe::words_from(settings, super::model::TIER_MODELS_KEY, false).unwrap_or_default();
    let suffix = settings.setting(crate::recipe::MODEL_WINDOW_SUFFIX_KEY).text().unwrap_or_default();
    let start = super::model::tier_model_id(&tier_models, &suffix, start);
    Some(same_tier_variant(settings, text("model"), &start))
}

/// `start` with the recorded model's window suffix when both are one tier: the suffix is a 1M window against the
/// bare id's 200k, so dropping it would shrink the seat's window on every relaunch.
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
