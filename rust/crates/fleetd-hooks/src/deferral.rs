//! Either way the deferral is counted (`hook.stats` `not_moved` by cause, `not_moved_rules` by rule). Never an `ask`: a
//! headless seat runs with permissions bypassed, so an ask would stall it.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::chains::{OwnedOn, OwnedSelectionDescriptor};
use crate::effects::is_not_moved;
use crate::host::{FactHost, Fault, RuleAnswer, RuleVerdict};
use crate::Event;

/// Rules whose answer is a note at most: their deferral is skipped, never a refusal.
pub const ADVISORY_RUNGS_KEY: &str = "judge.advisory_rungs";
/// The events (`Event` or `Event:Tool`) where a deny-capable rule's deferral refuses the call.
pub const REFUSES_ON_KEY: &str = "judge.deferral_refuses_on";
/// The rules whose own failure never refuses (`judge.capacity_rungs`, shared with the composer's raise exception).
pub const CAPACITY_RUNGS_KEY: &str = "judge.capacity_rungs";
/// The collective protections whose own `cannot_decide` refuses on a gate event.
pub const REFUSE_ON_CANNOT_DECIDE_KEY: &str = "hooks.refuse_on_cannot_decide";

/// The settings that say what a deferral means, read once per call from the effective settings (catalog defaults under
/// them, so an unset key reads the shipped default, never a list in this file).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeferralPolicy {
    pub advisory: Vec<String>,
    pub refuses_on: Vec<String>,
    pub capacity: Vec<String>,
    /// `hooks.refuse_on_cannot_decide`: the rules whose own `cannot_decide` refuses where a deferral would.
    pub undecided: Vec<String>,
}

fn words(settings: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    settings
        .get(key)
        .or_else(|| crate::facts::catalog_default(key))
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

fn spot_matches(spots: &[String], event: Event, tool: Option<&str>) -> bool {
    let ev = event.as_str();
    let whole = tool.map(|t| format!("{ev}:{t}"));
    spots.iter().any(|s| s == ev || whole.as_deref() == Some(s.as_str()))
}

impl DeferralPolicy {
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        Self {
            advisory: words(settings, ADVISORY_RUNGS_KEY),
            refuses_on: words(settings, REFUSES_ON_KEY),
            capacity: words(settings, CAPACITY_RUNGS_KEY),
            undecided: words(settings, REFUSE_ON_CANNOT_DECIDE_KEY),
        }
    }

    /// Whether `rung`'s own `cannot_decide` (fault `rule`, not a `not_moved:` deferral) refuses a call at
    /// `(event, tool)`: it is a listed collective protection and the spot is a gate event. One lookup in a list of a few
    /// names per verdict, only for a verdict that could not decide.
    pub fn refuses_undecided(&self, rung: &str, event: Event, tool: Option<&str>) -> bool {
        self.undecided.iter().any(|r| r == rung) && spot_matches(&self.refuses_on, event, tool)
    }

    /// Whether `rung`'s deferral refuses a call at `(event, tool)`.
    pub fn refuses(&self, rung: &str, event: Event, tool: Option<&str>) -> bool {
        !self.advisory.iter().any(|r| r == rung)
            && !self.capacity.iter().any(|r| r == rung)
            && spot_matches(&self.refuses_on, event, tool)
    }
}

/// One rule's deferral of one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deferral {
    pub rule: String,
    /// The cause token: what `not_moved:<cause>[:...]` names.
    pub cause: String,
    /// Optional detail suffix after `not_moved:<cause>:` (e.g. human stale-age wording or `"quiet"`).
    pub detail: Option<String>,
    /// Whether it refuses the call (deny-capable here) or is skipped with a note.
    pub refuses: bool,
}

/// The deferrals among a call's answers, in chain order.
pub fn deferrals(answers: &[RuleAnswer], event: Event, tool: Option<&str>, policy: &DeferralPolicy) -> Vec<Deferral> {
    answers
        .iter()
        .filter_map(|a| match &a.verdict {
            RuleVerdict::CannotDecide { why, .. } if is_not_moved(&a.verdict) => Some(Deferral {
                rule: a.id.clone(),
                cause: deferral_cause(why),
                detail: deferral_detail(why),
                refuses: policy.refuses(&a.id, event, tool),
            }),
            _ => None,
        })
        .collect()
}

/// The refusal the deny-capable deferrals compose, one line per rule; none when no deferral refuses.
pub fn refusal(deferrals: &[Deferral]) -> Option<String> {
    let lines: Vec<String> = deferrals
        .iter()
        .filter(|d| d.refuses)
        .map(|d| {
            format!(
                "rule {rule} cannot judge: {cause} missing (not_moved:{cause}). A guard that cannot read what it judges by \
                 refuses rather than let the call run unchecked; retry once it reads again.",
                rule = d.rule,
                cause = d.cause
            )
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The rules among a call's answers whose own `cannot_decide` refuses it ([`DeferralPolicy::refuses_undecided`]), in
/// chain order. A host or engine fault (wall, steps, memory, a throw, no answer) is never among them.
pub fn undecided(answers: &[RuleAnswer], event: Event, tool: Option<&str>, policy: &DeferralPolicy) -> Vec<String> {
    answers
        .iter()
        .filter(|a| {
            matches!(&a.verdict, RuleVerdict::CannotDecide { fault: Fault::Rule, .. })
                && !is_not_moved(&a.verdict)
                && policy.refuses_undecided(&a.id, event, tool)
        })
        .map(|a| a.id.clone())
        .collect()
}

/// The text inside a rule's `shell unread (...)` — its first unread reason — and, when that reason names a place, the
/// cause and where the sign stands (`line L`, or `line L, column C`). `None` when the reason carries no `why` at all.
fn unread_reason(why: &str) -> Option<(&str, Option<(&str, String)>)> {
    const UNREAD: &str = "shell unread (";
    let rest = &why[why.find(UNREAD)? + UNREAD.len()..];
    let reason = rest.rfind(')').map_or(rest, |end| &rest[..end]);
    let (reason, col) = match reason.rsplit_once(", column ") {
        Some((head, col)) if !col.is_empty() && col.bytes().all(|b| b.is_ascii_digit()) => (head, Some(col)),
        _ => (reason, None),
    };
    let place = reason.rsplit_once(", line ").and_then(|(cause, line)| {
        if line.is_empty() || !line.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let where_ = match col {
            Some(col) if cause == "quote" || cause == "backtick" => format!("line {line}, column {col}"),
            _ => format!("line {line}"),
        };
        Some((cause, where_))
    });
    Some((reason, place))
}

/// The refusal one listed rule's `cannot_decide` composes: the rule, why it could not read the call (the shell parser's first unread reason, with 1-based line number when known), and the readable form.
pub fn undecided_refusal(rule: &str, why: &str) -> String {
    if let Some((_, Some((cause, where_)))) = unread_reason(why) {
        if cause == "quote" || cause == "backtick" {
            return format!(
                "this line has an open sign: {cause} at {where_}; bash would not run it either. Put the pattern in single quotes. \
                 (setting {REFUSE_ON_CANNOT_DECIDE_KEY})"
            );
        }
    }
    let because = match unread_reason(why) {
        Some((_, Some((cause, where_)))) => format!("the shell parser could not read the command (could not read {where_}: {cause})"),
        Some((reason, None)) => format!("the shell parser could not read the command ({reason})"),
        None => format!("it could not tell what the call does ({why})"),
    };
    format!(
        "{rule} could not decide this call: {because}. It guards harm that reaches past this turn, so a call it cannot \
         read is refused, not let through. Write it as a plain command it can read: the git push, or the file read, \
         spelled out in literal words, not through a command substitution, a pipe or here-doc into a shell, eval, or a \
         variable the shell has yet to expand; for a text body (task comment, chat, dm), put it in a file and pass \
         --stdin < file. (setting {REFUSE_ON_CANNOT_DECIDE_KEY})"
    )
}

/// The rule that judges where a push goes.
pub const PUBLIC_PUSH: &str = "public-push";

/// Whether a local forge CLI command (`gh`, etc.) may publish, release, change visibility, fork/clone, or runs an
/// unread/missing subcommand. Read-only subcommands (`gh pr view`, `gh issue list`, `gh repo view`) and `--help`/`-h`
/// return false.
fn forge_may_leave(cmd: &Value) -> bool {
    let Some(args) = cmd["args"].as_array() else { return true };
    let mut verbs: Vec<(&str, bool)> = Vec::new();
    let mut i = 0;
    let mut has_long_help = false;
    let mut has_short_help = false;
    let mut after_dd = false;
    while i < args.len() {
        let w = &args[i];
        let text = w["text"].as_str().unwrap_or("");
        let dynamic = w["dynamic"] == true;
        if !after_dd && !dynamic && text == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && !dynamic && text == "--help" {
            has_long_help = true;
        }
        if !after_dd && !dynamic && text == "-h" {
            has_short_help = true;
        }
        if verbs.len() < 2 && verbs.first().map(|(t, _)| *t) != Some("api") {
            if dynamic {
                verbs.push((text, true));
            } else if !after_dd && text.starts_with('-') {
                if matches!(text, "-R" | "--repo") {
                    i += 1;
                }
            } else {
                verbs.push((text, false));
            }
        }
        i += 1;
    }
    match verbs.first().copied() {
        None | Some((_, true)) => !(has_long_help || has_short_help),
        Some(("api" | "release", false)) => !(has_long_help || has_short_help),
        Some(("repo", false)) => match verbs.get(1).copied() {
            None | Some((_, true)) => !(has_long_help || has_short_help),
            Some(("create" | "new" | "edit", false)) => !has_long_help,
            Some(("fork" | "clone", false)) => !(has_long_help || has_short_help),
            Some((_, false)) => false,
        },
        Some((_, false)) => false,
    }
}

/// Whether a local `git` command carries a pre-verb `-c` / `--config-env` (which can define aliases such as
/// `alias.p=push` or redirect remotes) or any dynamic pre-verb word / dynamic subcommand.
fn git_pre_verb_suspicious(cmd: &Value) -> bool {
    let Some(args) = cmd["args"].as_array() else { return true };
    let mut i = 0;
    while i < args.len() {
        let w = &args[i];
        if w["dynamic"] == true {
            return true;
        }
        let t = w["text"].as_str().unwrap_or("");
        if t == "-c"
            || (t.starts_with("-c") && t.len() > 2)
            || t == "--config-env"
            || t.starts_with("--config-env=")
        {
            return true;
        }
        if matches!(t, "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--attr-source") {
            if args.get(i + 1).is_some_and(|next| next["dynamic"] == true) {
                return true;
            }
            i += 2;
        } else if t.starts_with('-') {
            i += 1;
        } else {
            return false;
        }
    }
    false
}

/// Whether the command holds a push or outward forge act that is not shown to stay inside: read only after `public-push`
/// itself did not finish. False where shell parses cleanly with no outward forge act, no suspicious `git` pre-verb
/// config/dynamic subcommand, and either no push or every push stays on a local path or in repositories with a current
/// private check (and neither listed public nor an unread visibility cache). What this reading does not settle counts as
/// leaving.
pub(crate) fn push_may_leave(host: &mut dyn FactHost, command: &str, settings: &BTreeMap<String, Value>) -> bool {
    let Ok(shell) = host.read("shell.parse", &Value::Null) else { return true };
    if !shell["unread"].is_null() {
        return true;
    }
    let Some(commands) = shell["commands"].as_array() else { return true };
    let forge = words(settings, "judge.forge_clis");
    for cmd in commands {
        if cmd["origin"].as_str() == Some("remote") {
            continue;
        }
        let program = cmd["program"].as_str().unwrap_or("");
        if forge.iter().any(|f| f == program) && forge_may_leave(cmd) {
            return true;
        }
        if program == "git" && git_pre_verb_suspicious(cmd) {
            return true;
        }
    }
    let Ok(calls) = host.read("git.calls", &json!({ "verbs": ["push", "subtree"] })) else { return true };
    let pushes: Vec<&Value> = calls.as_array().into_iter().flatten().filter(|c| !c["push"].is_null() && c["help"] != true).collect();
    if pushes.is_empty() {
        return false;
    }
    // Config or branch state that this same command sets can send the push elsewhere than the config on disk says.
    let cmd_words: Vec<&str> = command.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).collect();
    if cmd_words.iter().any(|w| {
        ["config", "remote", "clone", "checkout", "switch", "branch", "c", "env", "export"].contains(w)
            || w.starts_with("GIT_")
    }) {
        return true;
    }
    let setting = |key: &str| settings.get(key).or_else(|| crate::facts::catalog_default(key)).cloned().unwrap_or(Value::Null);
    let asked = json!({ "public_repos": setting("judge.public_repos"), "visibility_cache": setting("judge.visibility_cache") });
    let Ok(list) = host.read("public.known", &asked) else { return true };
    if !list["unread"].is_null() {
        return true;
    }
    let known: Vec<&str> = list["known"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let private: Vec<&str> = list["private"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    !pushes.iter().all(|call| {
        let dest = &call["push"]["positional"][0];
        let to = dest["text"].as_str();
        if dest["dynamic"] == true || call["env"].as_object().is_some_and(|env| !env.is_empty()) {
            return false;
        }
        if to.is_some_and(|t| t == "." || t == ".." || t.starts_with('/') || t.starts_with("./") || t.starts_with("../")) {
            return true;
        }
        let Some(at) = call["at"].as_str() else { return false };
        let to: Vec<&str> = to.into_iter().collect();
        let Ok(goes) = host.read("git.push_to", &json!({ "dir": at, "to": to, "moved": [], "set": [] })) else { return false };
        let slugs: Vec<&str> = goes["slugs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        !slugs.is_empty()
            && slugs.iter().all(|s| {
                private.iter().any(|p| p.eq_ignore_ascii_case(s))
                    && !known.iter().any(|k| k.eq_ignore_ascii_case(s))
            })
            && goes["unknown"].as_array().is_some_and(Vec::is_empty)
            && goes["unsettled"] == false
            && goes["untold"].is_null()
    })
}

/// The refusal of a push whose judge did not finish.
pub(crate) fn unjudged_push(fault: Fault) -> String {
    format!(
        "{PUBLIC_PUSH} could not judge this push in time, run it again. The check stopped ({}) before it said where the push \
         goes, and a push that may leave our private repositories waits for that answer. If it says this twice, tell your \
         lead. (setting {REFUSE_ON_CANNOT_DECIDE_KEY})",
        fault.name()
    )
}

/// The note a skipped deferral leaves beside the call.
pub fn note(d: &Deferral) -> String {
    if d.cause == "door.sensor_board_stale" {
        let because = d.detail.as_deref().filter(|s| *s != "quiet").unwrap_or("the alarm board is stale");
        return format!(
            "[fleet {rule}] NOTE: {rule} skipped sensor checks ({because}); its answer here is advice only, so the \
             call goes on without it. Counted as not_moved:{cause}.",
            rule = d.rule,
            cause = d.cause
        );
    }
    format!(
        "[fleet {rule}] NOTE: {rule} could not answer this call ({cause} missing); its answer here is advice only, so the \
         call goes on without it. Counted as not_moved:{cause}.",
        rule = d.rule,
        cause = d.cause
    )
}

/// The note a skipped deferral emits, or `None` when the deferral is quieted (e.g. already noted once for this agent).
pub fn note_if_loud(d: &Deferral) -> Option<String> {
    if d.detail.as_deref() == Some("quiet") {
        None
    } else {
        Some(note(d))
    }
}

/// Extract the deferral cause token from a `not_moved:<cause>[:...]` detail string.
pub(crate) fn deferral_cause(why: &str) -> String {
    let rest = why.strip_prefix(crate::effects::NOT_MOVED_PREFIX).unwrap_or(why);
    let head = rest.split(':').next().unwrap_or(rest).trim();
    if head.is_empty() { "unknown".to_string() } else { head.to_string() }
}

/// Extract the optional detail suffix after `not_moved:<cause>:`.
pub(crate) fn deferral_detail(why: &str) -> Option<String> {
    let rest = why.strip_prefix(crate::effects::NOT_MOVED_PREFIX).unwrap_or(why);
    let (_, tail) = rest.split_once(':')?;
    let tail = tail.trim();
    (!tail.is_empty()).then(|| tail.to_string())
}

/// Publish the loaded rung table in `hook.stats` (`rungs_table`): each rung's `on`, and `advisory` naming the spots
/// where its deferral is skipped rather than refused (absent where it refuses everywhere it reads).
pub fn rungs_table_json(descriptors: &[OwnedSelectionDescriptor], policy: &DeferralPolicy) -> Value {
    Value::Array(
        descriptors
            .iter()
            .map(|d| {
                let mut row = Map::new();
                row.insert("name".into(), json!(d.id));
                let spots: Vec<(Event, Option<&str>, String)> = d
                    .on
                    .iter()
                    .map(|o| match o {
                        OwnedOn::Event(ev) => (*ev, None, ev.as_str().to_string()),
                        OwnedOn::Tool(ev, tool) => (*ev, Some(tool.as_str()), format!("{}:{tool}", ev.as_str())),
                    })
                    .collect();
                row.insert("on".into(), Value::Array(spots.iter().map(|(_, _, s)| json!(s)).collect()));
                let advisory: Vec<Value> = spots
                    .iter()
                    .filter(|(ev, tool, _)| !policy.refuses(&d.id, *ev, *tool))
                    .map(|(_, _, s)| json!(s))
                    .collect();
                if !advisory.is_empty() {
                    row.insert("advisory".into(), Value::Array(advisory));
                }
                Value::Object(row)
            })
            .collect(),
    )
}
