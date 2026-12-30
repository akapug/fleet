//! Writes go through the config writer (read again under its lock, a backup of what they replace); a file that is not a
//! JSON object, an `env` that is not an object, or a link where the file goes refuses the home and is left as it is.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite::{self, Unsaved};
use serde_json::{Map, Value};

pub const COMPACT_ENABLED_KEY: &str = "seatconfig.auto_compact_enabled";
pub const COMPACT_WINDOW_KEY: &str = "seatconfig.auto_compact_window";
/// Claude Code's own compaction switch (settings.json top level).
pub const COMPACT_ENABLED: &str = "autoCompactEnabled";
pub const AUTO_CONTINUE: &str = "autoContinueAtUsageLimit";
pub const AUTO_COMPACT_WINDOW_ENV: &str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
pub const SUBAGENT_CACHE_TTL_DEFAULT: &str = "1h";
pub const SUBAGENT_CACHE_TTL: &str = "subagentPromptCacheTtl";
/// Claude Code's own switch for its account question (2.1.339); read from a home's env when a session starts, never after.
pub const ACCOUNT_DIALOG_OFF: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";
pub const ACCOUNT_COPY_KEY: &str = "autoswitch.account_copy_auto_send";
pub const FRONT_KEY: &str = "skills.front";
pub const REST_KEY: &str = "skills.rest_listing";
/// The rest states fleet has shipped as skills.rest_listing. A hub skill held at one of them is fleet's own earlier word and
/// follows the setting; "on" and "off" are the home's.
pub const RENDERED_RESTS: [&str; 2] = ["name-only", "user-invocable-only"];
/// Claude Code's per-skill listing states (settings.json `skillOverrides`, 2.1.319).
pub const LISTING_STATES: [&str; 4] = ["on", "name-only", "user-invocable-only", "off"];
/// Skills no hub holds that are listed at the rest too, unless skills.front names them: those a Claude login syncs, and the longest of Claude Code's own.
pub const UNSHARED_REST: [&str; 19] = [
    "anthropic-skills:android-widget-builder", "anthropic-skills:built-in-browser", "anthropic-skills:chrome-browser",
    "anthropic-skills:computer-use", "anthropic-skills:deep-research", "anthropic-skills:docs", "anthropic-skills:docx",
    "anthropic-skills:google-workspace", "anthropic-skills:import-memory", "anthropic-skills:iphone-widget-builder",
    "anthropic-skills:morning", "anthropic-skills:pdf", "anthropic-skills:pptx", "anthropic-skills:skill-creator",
    "anthropic-skills:xlsx", "artifact-capabilities", "claude-api", "code-review", "dataviz",
];
pub const SKILL_LISTING_BUNDLED_CHARS: i64 = 9000;
pub const SKILL_LISTING_HEADROOM: f64 = 1.25;
pub const BUDGET_KEY: &str = "skillListingBudgetFraction";
pub const OVERRIDES_KEY: &str = "skillOverrides";
/// The window a home declaring no `env.CLAUDE_CODE_MAX_CONTEXT_TOKENS` runs (Claude Code 2.1.322 `fFr=200000`).
pub const LISTING_WINDOW_TOKENS: i64 = 200_000;
/// Harness characters per token in the listing budget (Claude Code 2.1.322 `xTn=4`).
pub const LISTING_CHARS_PER_TOKEN: i64 = 4;
/// Keys fleet once wrote and has retired, each with the one value fleet wrote: removed only while they still hold it.
pub const RETIRED_SETTINGS: [(&str, bool); 1] = [("promptSuggestionEnabled", false)];

/// The skill-listing inputs: the hub, skills.front, skills.rest_listing and the measured bundled need with its headroom.
#[derive(Debug, Clone)]
pub struct Listing {
    pub hub: PathBuf,
    pub front: BTreeSet<String>,
    pub rest: String,
    pub bundled: i64,
    pub headroom: f64,
    /// Optional state directory where fleet records the exact `skillOverrides` entries it wrote per home,
    /// so a fleet-written `"off"` moves with later `skills.rest_listing` changes or `skills.front` promotions
    /// without erasing a user-written `"on"` or `"off"`.
    pub rendered_dir: Option<PathBuf>,
}

/// Which homes ask no account question: those proven on a switch-pool account, the owner's accounts that seats share. A
/// project's own account, one off the pool plan, and a home a seat fleet may never answer for lives on keep the question;
/// the fleet home (the pool's link) and a switch's target are judged by their account alone, never kept by a guest seat.
#[derive(Debug, Clone, Default)]
pub struct AccountQuestion {
    /// Switch pool plan prefix, lowercased (`"max"`): a plan that does not start with it is not in the pool; empty names no pool.
    pub pool_plan: String,
    /// The accounts whose conversations are closed, by the rule the autoswitch pass answers by.
    pub closed: crate::accountpage::Closed,
    /// Homes, by real path, with the seat that keeps its question and why; never the fleet home (duty::lifecycle).
    pub kept: BTreeMap<PathBuf, String>,
}

/// What a home's word about the account question should be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionWord {
    Off,
    Asked(String),
    /// Its account or plan does not read: its word stays as it is.
    Unread(String),
}

impl AccountQuestion {
    pub fn word(&self, cdir: &Path) -> QuestionWord {
        let real = std::fs::canonicalize(cdir).unwrap_or_else(|_| cdir.to_path_buf());
        if let Some(why) = self.kept.get(&real) { return QuestionWord::Asked(why.clone()); }
        let Some(account) = crate::rehome::account_of(cdir) else { return QuestionWord::Unread("its account does not read".into()) };
        if let Some(why) = self.closed.why(&account) { return QuestionWord::Asked(why); }
        let Some(plan) = crate::rehome::plan_of(cdir) else { return QuestionWord::Unread(format!("the plan of {account} does not read")) };
        if self.pool_plan.is_empty() || !plan.starts_with(&self.pool_plan) { return QuestionWord::Asked(format!("{account} is not in the switch pool ({plan})")); }
        QuestionWord::Off
    }
}

/// What one pass renders into every home; a leg that is None leaves its keys as they are, and `notes` says why.
#[derive(Debug, Clone, Default)]
pub struct Want {
    pub compaction: Option<(bool, i64)>,
    pub subagent_ttl: Option<String>,
    pub listing: Option<Listing>,
    /// None: `autoswitch.account_copy_auto_send` is off, and a home's own word stays as it is.
    pub account_question: Option<AccountQuestion>,
    pub notes: Vec<String>,
}

fn words(settings: &Map<String, Value>, key: &str) -> Vec<String> {
    settings.get(key).and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

impl Want {
    /// The skill listing alone: what a home fleet only hooks gets (another family's Claude Code, whose compaction is its seat's).
    pub fn listing_only(&self) -> Want { Want { listing: self.listing.clone(), ..Want::default() } }

    /// The pass's inputs from the fleet settings (the shipped catalog under the host's file) and the skills hub.
    pub fn read(settings: &Map<String, Value>, hub: Option<PathBuf>) -> Want {
        let mut want = Want::default();
        match (settings.get(COMPACT_ENABLED_KEY).and_then(Value::as_bool), settings.get(COMPACT_WINDOW_KEY).and_then(Value::as_i64)) {
            (Some(on), Some(window)) if window > 0 => want.compaction = Some((on, window)),
            _ => want.notes.push(format!("compaction left as it is: {COMPACT_ENABLED_KEY} or {COMPACT_WINDOW_KEY} does not read")),
        }
        want.subagent_ttl = Some(SUBAGENT_CACHE_TTL_DEFAULT.to_owned());
        let rest = settings.get(REST_KEY).and_then(Value::as_str).unwrap_or("").to_owned();
        match hub.filter(|h| h.is_dir()) {
            None => want.notes.push("skill listing left as it is: the skills hub is absent".to_owned()),
            Some(_) if !LISTING_STATES.contains(&rest.as_str()) => {
                want.notes.push(format!("skill listing left as it is: {REST_KEY} must be one of {}, not {rest:?}", LISTING_STATES.join(", ")));
            }
            Some(hub) => {
                want.listing = Some(Listing {
                    hub,
                    front: words(settings, FRONT_KEY).into_iter().collect(),
                    rest,
                    bundled: SKILL_LISTING_BUNDLED_CHARS,
                    headroom: SKILL_LISTING_HEADROOM,
                    rendered_dir: None,
                });
            }
        }
        want
    }
}

/// One home's render: the file, the document to write (None: it already holds fleet's
/// keys), and what changed, said one item each.
#[derive(Debug)]
pub struct Plan {
    pub path: PathBuf,
    pub doc: Option<Map<String, Value>>,
    pub said: Vec<String>,
}

fn env_of<'a>(doc: &'a mut Map<String, Value>, what: &str) -> Result<Option<&'a mut Map<String, Value>>, String> {
    match doc.get_mut("env") {
        None => Ok(None),
        Some(Value::Object(env)) => Ok(Some(env)),
        Some(_) => Err(format!("its env is not an object: its {what} is left as it is")),
    }
}

fn env_mut<'a>(doc: &'a mut Map<String, Value>, what: &str) -> Result<&'a mut Map<String, Value>, String> {
    if !doc.contains_key("env") {
        doc.insert("env".to_owned(), Value::Object(Map::new()));
    }
    env_of(doc, what)?.ok_or_else(|| format!("its env did not take: its {what} is left as it is"))
}

pub fn with_compaction(doc: &mut Map<String, Value>, (enabled, window): (bool, i64)) -> Result<(), String> {
    env_mut(doc, "compaction")?.insert(AUTO_COMPACT_WINDOW_ENV.to_owned(), Value::String(window.to_string()));
    doc.insert(COMPACT_ENABLED.to_owned(), Value::Bool(enabled));
    doc.insert(AUTO_CONTINUE.to_owned(), Value::Bool(false));
    Ok(())
}

pub fn with_subagent_cache_ttl(doc: &mut Map<String, Value>, ttl: &str) {
    if ttl.is_empty() {
        doc.remove(SUBAGENT_CACHE_TTL);
    } else {
        doc.insert(SUBAGENT_CACHE_TTL.to_owned(), Value::String(ttl.to_owned()));
    }
}

pub fn retire(doc: &mut Map<String, Value>) {
    for (key, wrote) in RETIRED_SETTINGS {
        if doc.get(key) == Some(&Value::Bool(wrote)) {
            doc.remove(key);
        }
    }
}

/// The hub's skills (every non-dot entry holding a SKILL.md), sorted.
fn skill_names(hub: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(hub) else { return Vec::new() };
    let mut names: Vec<String> = rd.filter_map(Result::ok).filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.') && hub.join(n).join("SKILL.md").is_file()).collect();
    names.sort();
    names
}

pub fn description(path: &Path) -> String {
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else { return String::new() };
    let Ok(text) = std::str::from_utf8(&bytes) else { return String::new() };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---") else { return String::new() };
    let rest = rest.trim_start_matches([' ', '\t']);
    let Some(body) = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n')) else { return String::new() };
    let mut found = None;
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("---") && line[3..].bytes().all(|b| b == b' ' || b == b'\t') {
            break;
        }
        if let Some(v) = line.strip_prefix("description:") {
            found = Some(v);
            break;
        }
    }
    let Some(line) = found else { return String::new() };
    let value = line.trim_matches(|c| c == ' ' || c == '\t');
    if value.is_empty() || value.starts_with(['>', '|']) {
        return String::new();
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() > 1 && (chars[0] == '"' || chars[0] == '\'') && chars[chars.len() - 1] == chars[0] {
        return chars[1..chars.len() - 1].iter().collect();
    }
    value.to_owned()
}

fn rendered_ledger_path(dir: &Path, cdir: &Path) -> PathBuf {
    let real = std::fs::canonicalize(cdir).unwrap_or_else(|_| cdir.to_path_buf());
    let key = &fleetd_infra::crypto::sha256_hex(real.to_string_lossy().as_bytes())[..24];
    dir.join(format!("{key}.json"))
}

fn read_rendered(listing: &Listing, cdir: &Path) -> BTreeMap<String, String> {
    let Some(dir) = &listing.rendered_dir else { return BTreeMap::new() };
    let Ok(bytes) = fleetd_infra::fs::read_regular(&rendered_ledger_path(dir, cdir)) else { return BTreeMap::new() };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

// writes: fleet's own
fn write_rendered(listing: &Listing, cdir: &Path, rendered: &BTreeMap<String, String>) -> Result<(), String> {
    let Some(dir) = &listing.rendered_dir else { return Ok(()) };
    let path = rendered_ledger_path(dir, cdir);
    if rendered.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let body = serde_json::to_vec(rendered).map_err(|e| format!("{}: {e}", path.display()))?;
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{}.{}.{seq}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("rendered"), std::process::id()));
    std::fs::write(&tmp, body).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

fn skill_overrides(listing: &Listing, current: &Map<String, Value>, prior: &BTreeMap<String, String>) -> (Map<String, Value>, BTreeMap<String, String>) {
    let mut out = current.clone();
    let mut next = BTreeMap::new();
    for name in skill_names(&listing.hub).into_iter().chain(UNSHARED_REST.map(str::to_owned)) {
        let held = out.get(&name).and_then(Value::as_str);
        // Matching today's setting is not ownership: an explicit on/off must survive a later change or promotion,
        // while a value fleet itself rendered (a RENDERED_RESTS state, or an exact value recorded in the home's ledger)
        // moves with skills.rest_listing and clears on front promotion.
        let ours = held.is_some_and(|s| RENDERED_RESTS.contains(&s) || prior.get(&name).map(String::as_str) == Some(s));
        if listing.front.contains(&name) || listing.rest == "on" {
            if ours {
                out.remove(&name);
            }
        } else if ours || !out.contains_key(&name) {
            out.insert(name.clone(), Value::String(listing.rest.clone()));
            next.insert(name, listing.rest.clone());
        }
    }
    (out, next)
}

pub fn listing_need(listing: &Listing, overrides: &Map<String, Value>) -> i64 {
    let mut total = listing.bundled;
    for name in skill_names(&listing.hub) {
        let state = overrides.get(&name).and_then(Value::as_str).unwrap_or("on");
        if state == "off" || state == "user-invocable-only" {
            continue;
        }
        total += name.chars().count() as i64;
        if state == "on" {
            let desc = description(&listing.hub.join(&name).join("SKILL.md"));
            if !desc.is_empty() {
                total += desc.chars().count() as i64 + 2;
            }
        }
    }
    total
}

pub fn listing_fraction(need: i64, window_tokens: i64, headroom: f64) -> f64 {
    let target = need as f64 * headroom;
    let raw = ((target / (window_tokens * LISTING_CHARS_PER_TOKEN) as f64) / 1e-6).ceil() * 1e-6;
    (raw * 1e6).round() / 1e6
}

pub fn declared_window(doc: &Map<String, Value>) -> i64 {
    let raw = doc.get("env").and_then(|e| e.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"));
    let value = match raw {
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    value.filter(|&v| v > 0).unwrap_or(LISTING_WINDOW_TOKENS)
}

fn with_listing(doc: &mut Map<String, Value>, listing: &Listing, cdir: &Path) -> Result<BTreeMap<String, String>, String> {
    let current = match doc.get(OVERRIDES_KEY) {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(format!("{OVERRIDES_KEY} is not an object")),
    };
    let prior = read_rendered(listing, cdir);
    let (want, rendered) = skill_overrides(listing, &current, &prior);
    let need = listing_need(listing, &want);
    let fraction = listing_fraction(need, declared_window(doc), listing.headroom);
    // A home whose own fraction already covers the need keeps it: a larger budget is the owner's deliberate spend.
    let held = doc.get(BUDGET_KEY).filter(|v| v.is_number()).and_then(Value::as_f64);
    let budget = match held {
        Some(h) if h >= fraction => doc.get(BUDGET_KEY).cloned().unwrap_or(Value::Null),
        _ => serde_json::Number::from_f64(fraction).map(Value::Number).ok_or_else(|| format!("{BUDGET_KEY} {fraction} is not a number"))?,
    };
    if want.is_empty() {
        doc.remove(OVERRIDES_KEY);
    } else {
        doc.insert(OVERRIDES_KEY.to_owned(), Value::Object(want));
    }
    doc.insert(BUDGET_KEY.to_owned(), budget);
    Ok(rendered)
}

fn env_word<'a>(doc: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    doc.get("env").and_then(|e| e.get(key))
}

pub fn plan(cdir: &Path, want: &Want) -> Result<Plan, String> {
    let path = cdir.join("settings.json");
    let got = configwrite::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    plan_over(cdir, &got, want).map(|(plan, _)| plan)
}

fn plan_over(cdir: &Path, got: &configwrite::Read, want: &Want) -> Result<(Plan, Option<BTreeMap<String, String>>), String> {
    let path = got.path.clone();
    let held: Map<String, Value> = if got.content.trim().is_empty() {
        Map::new()
    } else {
        match serde_json::from_str::<Value>(&got.content) {
            Ok(Value::Object(m)) => m,
            Ok(_) => return Err(format!("{} is not a JSON object: its settings are left as they are", path.display())),
            Err(e) => return Err(format!("{} is not JSON ({e}): its settings are left as they are", path.display())),
        }
    };
    let mut doc = held.clone();
    let mut said = Vec::new();
    let mut rendered = None;
    let refused = |e: String| format!("{}: {e}", path.display());
    if let Some(compaction) = want.compaction {
        with_compaction(&mut doc, compaction).map_err(refused)?;
        if [COMPACT_ENABLED, AUTO_CONTINUE].iter().any(|k| held.get(*k) != doc.get(*k))
            || env_word(&held, AUTO_COMPACT_WINDOW_ENV) != env_word(&doc, AUTO_COMPACT_WINDOW_ENV) {
            said.push(format!("compaction: {COMPACT_ENABLED}={}, window {}, {AUTO_CONTINUE}=false", compaction.0, compaction.1));
        }
    }
    if let Some(ttl) = &want.subagent_ttl {
        with_subagent_cache_ttl(&mut doc, ttl);
        if held.get(SUBAGENT_CACHE_TTL) != doc.get(SUBAGENT_CACHE_TTL) {
            said.push(format!("subagent cache ttl: {}", if ttl.is_empty() { "removed" } else { ttl }));
        }
    }
    if let Some(listing) = &want.listing {
        rendered = Some(with_listing(&mut doc, listing, cdir).map_err(refused)?);
        if held.get(OVERRIDES_KEY) != doc.get(OVERRIDES_KEY) || held.get(BUDGET_KEY) != doc.get(BUDGET_KEY) {
            let hidden = doc.get(OVERRIDES_KEY).and_then(Value::as_object)
                .map_or(0, |o| o.values().filter(|v| v.as_str() == Some(listing.rest.as_str())).count());
            said.push(format!("skill listing: {hidden} skill(s) at {} outside {FRONT_KEY}", listing.rest));
        }
    }
    if let Some(question) = &want.account_question {
        let mut told = None;
        match question.word(cdir) {
            QuestionWord::Off => {
                env_mut(&mut doc, "account question").map_err(refused)?.insert(ACCOUNT_DIALOG_OFF.to_owned(), Value::String("1".into()));
                told = Some("account question: off, a shared account".to_owned());
            }
            QuestionWord::Asked(why) => if let Some(env) = env_of(&mut doc, "account question").map_err(refused)? {
                env.remove(ACCOUNT_DIALOG_OFF);
                told = Some(format!("account question: asked again ({why})"));
            },
            QuestionWord::Unread(_) => {}
        }
        if env_word(&held, ACCOUNT_DIALOG_OFF) != env_word(&doc, ACCOUNT_DIALOG_OFF) { said.extend(told); }
    }
    retire(&mut doc);
    for (key, _) in RETIRED_SETTINGS {
        if held.contains_key(key) && !doc.contains_key(key) {
            said.push(format!("retired: {key}"));
        }
    }
    let doc = (doc != held).then_some(doc);
    Ok((Plan { path, doc, said }, rendered))
}

/// Write one home's plan through the config writer: the home's file is planned again as
/// it stands under the writer's lock ([`configwrite::update`]), and what it replaces is backed up. -> true when it wrote.
// writes: <claude home>/settings.json; named seatconfig.claude_homes
pub fn apply(plan: &Plan, want: &Want, backups: &Path) -> Result<bool, String> {
    let (Some(_), Some(cdir)) = (&plan.doc, plan.path.parent()) else { return Ok(false) };
    let named = |e: String| format!("{}: {e}", plan.path.display());
    let mut rendered = None;
    let wrote = configwrite::update(&plan.path, "json", backups, |got| {
        let (planned, next_rendered) = plan_over(cdir, got, want)?;
        let Some(doc) = planned.doc else { return Ok(None) };
        rendered = next_rendered;
        serde_json::to_string_pretty(&Value::Object(doc)).map(|body| Some(format!("{body}\n"))).map_err(|e| named(e.to_string()))
    });
    let changed = wrote.map(|w| w.is_some()).map_err(|why| match why {
        Unsaved::Change(why) => why,
        Unsaved::Read(e) | Unsaved::Write(e) => named(e.to_string()),
    })?;
    if changed {
        if let (Some(listing), Some(rendered)) = (&want.listing, &rendered) {
            write_rendered(listing, cdir, rendered)?;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> { v.as_object().cloned().unwrap() }

    #[test]
    fn a_retired_key_goes_only_while_it_holds_fleets_value() {
        let mut ours = map(json!({"promptSuggestionEnabled": false}));
        retire(&mut ours);
        assert!(ours.is_empty());
        let mut theirs = map(json!({"promptSuggestionEnabled": true}));
        retire(&mut theirs);
        assert_eq!(theirs["promptSuggestionEnabled"], json!(true));
    }
}
