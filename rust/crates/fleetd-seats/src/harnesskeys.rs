//! What fleet renders into each Claude config home's `settings.json`, beside the hook rows (crate::seathooks), the role
//! recipes (crate::roles) and the skills link (crate::home): gen3 fleetd/seatconfig.py `plan_settings`, `with_compaction`,
//! `with_no_auto_continue`, `with_subagent_cache_ttl`, `skill_overrides`, `listing_fraction` and
//! `retire_settings` (read at fleet-gen3-archive 47b4f3cf50, 2ccce459a1), rendered by gen3 scripts/seat_config.py after every
//! release selection. Gen5 runs it at every green flip (crate::duty::converge_harness_keys), at a Claude seat's launch, and
//! on `fleet seat supervise --render-harness-keys [--apply]`.
//!
//! THE KEYS, each fleet's word, every other key and env word the home's own:
//! * the compaction: `autoCompactEnabled` and `env.CLAUDE_CODE_AUTO_COMPACT_WINDOW` from seatconfig.auto_compact_enabled and
//!   seatconfig.auto_compact_window, and `autoContinueAtUsageLimit: false` beside them (fleet's modes govern spend);
//! * the subagents' prompt-cache lifetime: `subagentPromptCacheTtl` from seatconfig.subagent_prompt_cache_ttl, removed when
//!   the word is empty or one Claude Code ignores;
//! * the model's skill listing: `skillOverrides` (every hub skill outside skills.front at skills.rest_listing) and
//!   `skillListingBudgetFraction` sized from the shipped descriptions against the home's declared window; a home whose own
//!   fraction already covers the need keeps it;
//! * a retired key (`promptSuggestionEnabled: false`, gen3 RETIRED_SETTINGS) is removed while it holds fleet's old value.
//!
//! Experimental code mode (`env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE`, gen3 `with_code_mode`) is NOT here: crate::seathooks
//! `with_code_mode` converges it on the hook-home pass and at a Claude seat's start (neon 6240b31b06), one writer for it.
//! This module never opens `.claude.json` (its consent flag is the user's).
//!
//! Writes go through the config writer (a CAS on the revision read, a backup of what they replace); a file that is not a
//! JSON object, an `env` that is not an object, or a link where the file goes refuses the home and is left as it is.
//!
//! WHY (12-14, meta a613f6ba): gen5 ported the readers of these keys (fleetd-front claudewrites.rs `read_subagent_cache_ttl`,
//! `read_budget`, `read_listing`, `read_compaction`) and no writer, so a home gen3 never rendered (a new Orca profile) or
//! a key a person changed was never brought back to fleet's word.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite;
use serde_json::{Map, Value};

pub const COMPACT_ENABLED_KEY: &str = "seatconfig.auto_compact_enabled";
pub const COMPACT_WINDOW_KEY: &str = "seatconfig.auto_compact_window";
/// Claude Code's own compaction switch (settings.json top level).
pub const COMPACT_ENABLED: &str = "autoCompactEnabled";
/// Claude Code defaults it true: an open session waits out a usage limit and resumes spending by itself (gen3 task/12766).
pub const AUTO_CONTINUE: &str = "autoContinueAtUsageLimit";
pub const AUTO_COMPACT_WINDOW_ENV: &str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
pub const SUBAGENT_CACHE_TTL_KEY: &str = "seatconfig.subagent_prompt_cache_ttl";
pub const SUBAGENT_CACHE_TTL: &str = "subagentPromptCacheTtl";
/// The values Claude Code reads (v2.1.242+); any other it ignores, so fleet renders none other.
pub const SUBAGENT_CACHE_TTLS: [&str; 2] = ["1h", "5m"];
pub const FRONT_KEY: &str = "skills.front";
pub const REST_KEY: &str = "skills.rest_listing";
/// Claude Code's per-skill listing states (settings.json `skillOverrides`, 2.1.319).
pub const LISTING_STATES: [&str; 4] = ["on", "name-only", "user-invocable-only", "off"];
pub const BUNDLED_KEY: &str = "seatconfig.skill_listing_bundled_chars";
pub const HEADROOM_KEY: &str = "seatconfig.skill_listing_headroom";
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
}

/// What one pass renders into every home; a leg that is None leaves its keys as they are, and `notes` says why.
#[derive(Debug, Clone, Default)]
pub struct Want {
    pub compaction: Option<(bool, i64)>,
    pub subagent_ttl: Option<String>,
    pub listing: Option<Listing>,
    pub notes: Vec<String>,
}

fn words(settings: &Map<String, Value>, key: &str) -> Vec<String> {
    settings.get(key).and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

impl Want {
    /// The pass's inputs from the fleet settings (the shipped catalog under the host's file) and the skills hub.
    pub fn read(settings: &Map<String, Value>, hub: Option<PathBuf>) -> Want {
        let mut want = Want::default();
        match (settings.get(COMPACT_ENABLED_KEY).and_then(Value::as_bool), settings.get(COMPACT_WINDOW_KEY).and_then(Value::as_i64)) {
            (Some(on), Some(window)) if window > 0 => want.compaction = Some((on, window)),
            _ => want.notes.push(format!("compaction left as it is: {COMPACT_ENABLED_KEY} or {COMPACT_WINDOW_KEY} does not read")),
        }
        let ttl = settings.get(SUBAGENT_CACHE_TTL_KEY).and_then(Value::as_str).unwrap_or("").trim();
        want.subagent_ttl = Some(if SUBAGENT_CACHE_TTLS.contains(&ttl) { ttl.to_owned() } else { String::new() });
        let rest = settings.get(REST_KEY).and_then(Value::as_str).unwrap_or("").to_owned();
        match hub.filter(|h| h.is_dir()) {
            None => want.notes.push("skill listing left as it is: the skills hub is absent".to_owned()),
            Some(_) if !LISTING_STATES.contains(&rest.as_str()) => {
                want.notes.push(format!("skill listing left as it is: {REST_KEY} must be one of {}, not {rest:?}", LISTING_STATES.join(", ")));
            }
            Some(hub) => match (settings.get(BUNDLED_KEY).and_then(Value::as_i64), settings.get(HEADROOM_KEY).and_then(Value::as_f64)) {
                (Some(bundled), Some(headroom)) if bundled >= 0 && headroom > 0.0 => {
                    want.listing = Some(Listing { hub, front: words(settings, FRONT_KEY).into_iter().collect(), rest, bundled, headroom });
                }
                _ => want.notes.push(format!("skill listing left as it is: {BUNDLED_KEY} or {HEADROOM_KEY} does not read")),
            },
        }
        want
    }
}

/// One home's render: the file, the revision it was read at, the document to write (None: it already holds fleet's
/// keys), and what changed, said one item each.
#[derive(Debug)]
pub struct Plan {
    pub path: PathBuf,
    pub revision: String,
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

/// gen3 `with_compaction` and `with_no_auto_continue`.
pub fn with_compaction(doc: &mut Map<String, Value>, (enabled, window): (bool, i64)) -> Result<(), String> {
    env_mut(doc, "compaction")?.insert(AUTO_COMPACT_WINDOW_ENV.to_owned(), Value::String(window.to_string()));
    doc.insert(COMPACT_ENABLED.to_owned(), Value::Bool(enabled));
    doc.insert(AUTO_CONTINUE.to_owned(), Value::Bool(false));
    Ok(())
}

/// gen3 `with_subagent_cache_ttl`: the key set, or removed for "".
pub fn with_subagent_cache_ttl(doc: &mut Map<String, Value>, ttl: &str) {
    if ttl.is_empty() {
        doc.remove(SUBAGENT_CACHE_TTL);
    } else {
        doc.insert(SUBAGENT_CACHE_TTL.to_owned(), Value::String(ttl.to_owned()));
    }
}

/// gen3 `retire_settings`: a retired key is removed only while it still holds the value fleet wrote.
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

/// A skill's frontmatter description when it is one plain line, else "" (gen3 seatconfig.py `_description`), read only
/// inside the frontmatter, as `fleet claude-changes` reads it (fleetd-front claudewrites.rs `skill_description`): a
/// `description:` line in the body is no description.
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

/// gen3 `skill_overrides`: every hub skill outside the front at `rest`; an entry the home holds for a skill outside the hub,
/// or at another state, is its own and stays; a front skill set to `rest` is listed again.
pub fn skill_overrides(listing: &Listing, current: &Map<String, Value>) -> Map<String, Value> {
    let mut out = current.clone();
    let rest = Value::String(listing.rest.clone());
    for name in skill_names(&listing.hub) {
        if listing.front.contains(&name) {
            if out.get(&name) == Some(&rest) {
                out.remove(&name);
            }
        } else if listing.rest == "on" {
            if out.get(&name).and_then(Value::as_str) == Some("on") {
                out.remove(&name);
            }
        } else if !out.contains_key(&name) {
            out.insert(name, rest.clone());
        }
    }
    out
}

/// gen3 `listing_chars` + `listing_need`: the characters the listing spends on the hub's skills under these overrides,
/// plus the bundled descriptions the harness keeps first.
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

/// gen3 `listing_fraction`: the smallest fraction whose `floor(window*4*fraction)` covers `need * headroom`, rounded up to
/// the next 1e-6.
pub fn listing_fraction(need: i64, window_tokens: i64, headroom: f64) -> f64 {
    let target = need as f64 * headroom;
    let raw = ((target / (window_tokens * LISTING_CHARS_PER_TOKEN) as f64) / 1e-6).ceil() * 1e-6;
    (raw * 1e6).round() / 1e6
}

/// gen3 `declared_window`: `env.CLAUDE_CODE_MAX_CONTEXT_TOKENS` when it is a positive integer, else the harness default.
pub fn declared_window(doc: &Map<String, Value>) -> i64 {
    let raw = doc.get("env").and_then(|e| e.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"));
    let value = match raw {
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Number(n)) => n.as_i64(),
        _ => None,
    };
    value.filter(|&v| v > 0).unwrap_or(LISTING_WINDOW_TOKENS)
}

fn with_listing(doc: &mut Map<String, Value>, listing: &Listing) -> Result<(), String> {
    let current = match doc.get(OVERRIDES_KEY) {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(format!("{OVERRIDES_KEY} is not an object")),
    };
    let want = skill_overrides(listing, &current);
    // The need is measured under the overrides this render writes (gen3 `listing_chars` recomputes them from `current`):
    // measured under the held ones, a fresh home counted every hidden skill and kept that bloated fraction for ever.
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
    Ok(())
}

fn env_word<'a>(doc: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    doc.get("env").and_then(|e| e.get(key))
}

/// What fleet renders into one home's settings.json (gen3 `plan_settings`), read once; Err names why the home is refused
/// and left as it is.
pub fn plan(cdir: &Path, want: &Want) -> Result<Plan, String> {
    let path = cdir.join("settings.json");
    let got = configwrite::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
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
        with_listing(&mut doc, listing).map_err(refused)?;
        if held.get(OVERRIDES_KEY) != doc.get(OVERRIDES_KEY) || held.get(BUDGET_KEY) != doc.get(BUDGET_KEY) {
            let hidden = doc.get(OVERRIDES_KEY).and_then(Value::as_object)
                .map_or(0, |o| o.values().filter(|v| v.as_str() == Some(listing.rest.as_str())).count());
            said.push(format!("skill listing: {hidden} hub skill(s) at {} outside {FRONT_KEY}", listing.rest));
        }
    }
    retire(&mut doc);
    for (key, _) in RETIRED_SETTINGS {
        if held.contains_key(key) && !doc.contains_key(key) {
            said.push(format!("retired: {key}"));
        }
    }
    let doc = (doc != held).then_some(doc);
    Ok(Plan { path, revision: got.revision, doc, said })
}

/// Write one home's plan through the config writer: the revision read must still stand, and what it replaces is backed up.
pub fn apply(plan: &Plan, backups: &Path) -> Result<bool, String> {
    let Some(doc) = &plan.doc else { return Ok(false) };
    let body = serde_json::to_string_pretty(&Value::Object(doc.clone())).map_err(|e| format!("{}: {e}", plan.path.display()))?;
    configwrite::write(&plan.path, &format!("{body}\n"), &plan.revision, "json", backups)
        .map_err(|e| format!("{}: {e}", plan.path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> { v.as_object().cloned().unwrap() }

    #[test]
    fn the_listing_fraction_rounds_up_on_the_declared_window() {
        assert_eq!(listing_fraction(9000, 200_000, 1.25), 0.014063);
        assert_eq!(declared_window(&map(json!({"env": {"CLAUDE_CODE_MAX_CONTEXT_TOKENS": " 400000 "}}))), 400_000);
        assert_eq!(declared_window(&map(json!({"env": {"CLAUDE_CODE_MAX_CONTEXT_TOKENS": "x"}}))), LISTING_WINDOW_TOKENS);
    }

    #[test]
    fn a_description_is_read_only_inside_the_frontmatter() {
        let dir = std::env::temp_dir().join(format!("gen5-harnesskeys-desc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body_only = dir.join("body.md");
        std::fs::write(&body_only, "---\nname: x\n---\ndescription: not the frontmatter\n").unwrap();
        assert_eq!(description(&body_only), "", "a description: line in the body is no description");
        let quoted = dir.join("quoted.md");
        std::fs::write(&quoted, "---\nname: x\ndescription: \"Does x.\"\n---\nbody\n").unwrap();
        assert_eq!(description(&quoted), "Does x.");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_need_is_measured_under_the_overrides_the_render_writes() {
        let hub = std::env::temp_dir().join(format!("gen5-harnesskeys-need-{}", std::process::id()));
        for (name, desc) in [("alpha", "Alpha does a thing."), ("beta", "Beta does another.")] {
            std::fs::create_dir_all(hub.join(name)).unwrap();
            std::fs::write(hub.join(name).join("SKILL.md"), format!("---\ndescription: {desc}\n---\n")).unwrap();
        }
        let listing = Listing { hub: hub.clone(), front: ["alpha".to_owned()].into_iter().collect(), rest: "user-invocable-only".into(), bundled: 9000, headroom: 1.25 };
        let mut fresh = Map::new();
        with_listing(&mut fresh, &listing).unwrap();
        // alpha listed whole (5 + 19 + 2), beta hidden: 9026 * 1.25 / 800000, rounded up to 1e-6.
        assert_eq!(fresh[BUDGET_KEY], json!(0.014104), "a fresh home is sized under the overrides written: {fresh:?}");
        let _ = std::fs::remove_dir_all(&hub);
    }

    #[test]
    fn a_retired_key_goes_only_while_it_holds_fleets_value() {
        let mut ours = map(json!({"promptSuggestionEnabled": false}));
        retire(&mut ours);
        assert!(ours.is_empty());
        let mut theirs = map(json!({"promptSuggestionEnabled": true}));
        retire(&mut theirs);
        assert_eq!(theirs["promptSuggestionEnabled"], json!(true));
    }

    #[test]
    fn non_positive_headroom_or_negative_bundled_leaves_listing_as_is() {
        let hub = std::env::temp_dir().join(format!("gen5-harnesskeys-bounds-{}", std::process::id()));
        std::fs::create_dir_all(&hub).unwrap();
        for (bundled, headroom) in [(9000, 0.0), (9000, -1.25), (-1, 1.25)] {
            let s = map(json!({
                COMPACT_ENABLED_KEY: true,
                COMPACT_WINDOW_KEY: 500_000,
                REST_KEY: "user-invocable-only",
                BUNDLED_KEY: bundled,
                HEADROOM_KEY: headroom,
            }));
            let want = Want::read(&s, Some(hub.clone()));
            assert!(want.listing.is_none(), "bundled={bundled} headroom={headroom} must not build a listing: {want:?}");
            assert!(want.notes.iter().any(|n| n.contains("skill listing left as it is")), "{want:?}");
        }
        let ok = map(json!({
            COMPACT_ENABLED_KEY: true,
            COMPACT_WINDOW_KEY: 500_000,
            REST_KEY: "user-invocable-only",
            BUNDLED_KEY: 0,
            HEADROOM_KEY: 1.0,
        }));
        assert!(Want::read(&ok, Some(hub.clone())).listing.is_some(), "0 bundled with positive headroom sizes for the hub alone");
        let _ = std::fs::remove_dir_all(&hub);
    }
}
