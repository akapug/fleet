//! Fast path: when `hooks.owner_turn_pass_kinds` is empty (`[]`, shipped default), this module returns immediately
//! with zero transcript reads and zero change to any guard verdict.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use fleetd_infra::guardmodes;
use serde_json::{Map, Value};

use crate::host::{RuleAnswer, RuleVerdict};
use crate::settle::owner_provenance::StopTurn;
use crate::{Call, Event};

/// Owner-only allowlist setting naming the PreToolUse guard kinds that may pass on an owner-opened turn.
pub const SETTING_KEY: &str = "hooks.owner_turn_pass_kinds";

/// The 8 canonical guard kinds recognized by `hooks.owner_turn_pass_kinds`.
pub const VALID_KINDS: &[&str] = &[
    "cost", "file", "git", "landing", "delete", "login", "public", "money",
];

/// One guard refusal converted to an owner-directed pass with its provenance-verified owner-words record id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerPass {
    pub rule: String,
    pub guard_kind: String,
    pub owner_record_id: String,
}

/// Configured canonical guard kinds from live settings (`[]` when absent or empty).
pub fn configured_kinds(settings: &BTreeMap<String, Value>) -> BTreeSet<String> {
    let Some(items) = settings.get(SETTING_KEY).and_then(Value::as_array) else {
        return BTreeSet::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|w| VALID_KINDS.contains(w))
        .map(str::to_owned)
        .collect()
}

/// Map a PreToolUse refusing `(rule_id, verdict_name)` pair to its canonical guard kind.
///
/// `verdict_name` takes precedence for multi-verdict rules (`file-write` emitting `destructive-path` /
/// `destructive-git` vs `protected-write` / `shared-write` / `home-write`, and `public-push` emitting
/// `no-such-remote` / `kept-main`). Unmapped guards (e.g. spawn/brief gates, `hub-kept`: what no setting opens, and a bare `file-write`: a
/// call it could not judge) return `None` and stay refused.
pub fn guard_kind(rule_id: &str, verdict_name: Option<&str>) -> Option<&'static str> {
    let rung = verdict_name.filter(|s| !s.is_empty()).unwrap_or(rule_id);
    match rung {
        "destructive-path" | "destructive-git" => Some("delete"),
        "credential-read" | "owner-door" => Some("login"),
        "public-push" | "post-guard" => Some("public"),
        "actions" | "fable-spawn" => Some("money"),
        "force-push" | "no-such-remote" | "kept-main" => Some("landing"),
        "hub-cost" | "hub-load-guard" | "max-command-chars" => Some("cost"),
        "shared-checkout" | "rooms" | "forced-room" | "address" | "stash-lane" | "seat-attribution" => Some("git"),
        "protected-write"
        | "shared-write"
        | "home-write"
        | "edit-past-cap"
        | "instruction-bloat"
        | "staging-dump"
        | "owner-posture"
        | "memory-stamp"
        | "legacy-fence"
        | "cut-text"
        | "image-read"
        | "transcript-read"
        | "pane-typing"
        | "pkill-pattern"
        | "sidechain-beacon" => Some("file"),
        _ => None,
    }
}

/// Provenance check for an owner-opened turn (`admit_midturn = false`).
///
/// Fails closed (`None`) for native subagents (`agent_id` / `agentId` / `isSidechain` on the hook payload),
/// headless helpers (`FLEET_HELPER_AGENT` in caller env), missing/unreadable transcripts or send ledgers,
/// services/timers, relays (`[from ...]`), `promptSource == "pasted"`, and pure `<pasted_content>` prompts.
pub fn owner_opened_turn_record_id(
    payload: &Map<String, Value>,
    environ: &BTreeMap<String, String>,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
) -> Option<String> {
    if ["isSidechain", "agentId", "agent_id"]
        .iter()
        .any(|k| payload.get(*k).is_some_and(crate::facts::truthy))
    {
        return None;
    }
    if environ
        .get(fleetd_chat::delivery::HELPER_AGENT_ENV)
        .is_some_and(|v| !v.trim().is_empty())
    {
        return None;
    }
    let turn = StopTurn::read(payload, settings)?;
    turn.owner_opened_record_id(global_dir, settings)
}

/// Note attached to an allowed PreToolUse answer when an owner-opened turn passed a guard.
pub fn pass_note(rule: &str, kind: &str, record_id: &str) -> String {
    format!("[fleet owner-turn] passed {rule} (kind={kind}) under owner-opened turn, record {record_id}")
}

/// What his directed turn lets through of one call, each refusal as it arrives: the chain then goes on, to what the same rule
/// has behind it (`Facts.passed_over`) and to the rules behind that one. A refusal of no pressed kind stands, and with it the
/// whole call is refused: the caller then says and counts none of `passes`.
pub(crate) struct TurnPass<'a> {
    call: &'a Call,
    environ: &'a BTreeMap<String, String>,
    global_dir: &'a Path,
    settings: &'a BTreeMap<String, Value>,
    kinds: BTreeSet<String>,
    record_id: OnceCell<Option<String>>,
    asked_past: BTreeSet<String>,
    pub passes: Vec<OwnerPass>,
}

impl<'a> TurnPass<'a> {
    pub fn new(call: &'a Call, environ: &'a BTreeMap<String, String>, global_dir: &'a Path, settings: &'a BTreeMap<String, Value>) -> Self {
        let kinds = if call.event() == Event::PreToolUse { configured_kinds(settings) } else { BTreeSet::new() };
        Self { call, environ, global_dir, settings, kinds, record_id: OnceCell::new(), asked_past: BTreeSet::new(), passes: Vec::new() }
    }

    /// Nothing passes: somebody from outside asked in this turn too (crate::outside_turn), and the narrower holds.
    pub fn shut(&mut self) { self.kinds.clear(); }

    /// Whether the refusal `name` of `rule` passes; a pass is noted once.
    pub fn passes(&mut self, rule: &str, name: Option<&str>) -> bool {
        let Some(kind) = guard_kind(rule, name).filter(|k| self.kinds.contains(*k)) else { return false };
        let proven = self.record_id.get_or_init(|| owner_opened_turn_record_id(self.call.payload(), self.environ, self.global_dir, self.settings));
        let Some(owner_record_id) = proven.clone() else { return false };
        if self.asked_past.insert(guardmodes::id(rule, name)) {
            let rule = name.filter(|s| !s.is_empty()).unwrap_or(rule).to_owned();
            self.passes.push(OwnerPass { rule, guard_kind: kind.to_owned(), owner_record_id });
        }
        true
    }

    /// Take a passing refusal out of `row`. The id that comes back, once, is the refusal the rule is to be asked past.
    /// A call the rule could not judge is of no kind, so it stands.
    pub fn answer(&mut self, row: &mut RuleAnswer) -> Option<String> {
        let RuleVerdict::Refuse { name, .. } = &row.verdict else { return None };
        let name = name.clone();
        let before = self.asked_past.len();
        if !self.passes(&row.id, name.as_deref()) {
            return None;
        }
        row.verdict = RuleVerdict::Abstain;
        row.effects.clear();
        (self.asked_past.len() > before).then(|| guardmodes::id(&row.id, name.as_deref()))
    }
}
