//! All 16 `GET /api/owner/*` Owner Door reads (`ownerweb.py`, `ownerforms.py`, `ownerold.py`).
//!
//! Every file read uses `fleetd_infra::fs::open_no_follow` with an explicit byte bound and
//! propagates errors rather than failing open. Secrets and credentials are never echoed.

use crate::backing::{read_cached_bounded_bytes, read_json_document, ReadError};
use crate::settings::ConsoleSettings;
use crate::decisions::DecisionStore;
use fleetd_chat::rows::read_checked;
use fleetd_chat::store::ChatStore;
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::fs::configwrite;
use fleetd_infra::time::{UtcTimestamp, Zone};
use fleetd_store::config_kind;
use fleetd_store::secret_names::is_secret_filename;
use fleetd_store::settings::{products::Product, val};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub(crate) const ACCOUNT_FIELDS: [(&str, &str); 15] = [
    ("vendor", "Vendor"), ("plan", "Plan"), ("count", "How many"), ("price_month", "Price a month"),
    ("billing", "Billing"), ("good_for", "Good for"), ("not_for", "Not for"),
    ("reach", "How an agent reaches it"), ("renews_on", "Renews on (YYYY-MM-DD)"),
    ("allowance", "Allowance"), ("key_where", "Where its key is kept (never the key)"),
    ("owner_project", "Owner project"), ("measured_as", "Measured as (the usage name it is read under)"),
    ("plan_policy", "Plan policy (JSON, one line)"), ("notes", "Notes"),
];

pub(crate) const DIAL_KEY: &str = "friction_dial";
pub(crate) const DIAL_MIN: i64 = 2;
pub(crate) const DIAL_MAX: i64 = 50;
pub(crate) const DIAL_DEFAULT: i64 = 5;
pub(crate) const MEMBER_ID_LEN: usize = 16;
const REVIEW_STMT_CAP: usize = 600;
const CONFIG_BACKUPS_SHOWN: usize = 10;

const REBOOT_PRESETS: [(&str, &str, &str); 3] = [
    ("as-is", "All active, as is", "every seat up now comes back as it is; seats down now stay down"),
    ("leads", "Leads only", "each project's lead comes back as it is; the rest stay down"),
    ("down", "Everything down", "every seat stays down"),
];

pub(crate) struct ToggleSpec {
    pub(crate) name: &'static str,
    pub(crate) key: &'static str,
    pub(crate) on_str: Option<&'static str>,
    default_bool: bool,
    default_str: Option<&'static str>,
    producers: &'static [&'static str],
}

pub(crate) const TOGGLES: [ToggleSpec; 13] = [
    ToggleSpec { name: "headline", key: "away.ending_mode", on_str: Some("headline"), default_bool: false, default_str: Some("headline"), producers: &["hooks:away"] },
    ToggleSpec { name: "stop_ending", key: "away.ending_enforced", on_str: None, default_bool: true, default_str: None, producers: &["hooks:away"] },
    ToggleSpec { name: "notifications", key: "alive.notifications", on_str: None, default_bool: false, default_str: None, producers: &["owner-notify"] },
    ToggleSpec { name: "mood", key: "alive.mood", on_str: None, default_bool: true, default_str: None, producers: &["seats:verbs", "bones:mood"] },
    ToggleSpec { name: "teammates", key: "alive.teammates", on_str: None, default_bool: false, default_str: None, producers: &["bones:feedback"] },
    ToggleSpec { name: "statusline", key: "alive.statusline", on_str: None, default_bool: false, default_str: None, producers: &["seat-hooks"] },
    ToggleSpec { name: "feedback", key: "alive.feedback", on_str: None, default_bool: true, default_str: None, producers: &["queue-pull"] },
    ToggleSpec { name: "culture_store", key: "inject.enabled", on_str: None, default_bool: true, default_str: None, producers: &["hooks:whisper"] },
    ToggleSpec { name: "actuators", key: "actuators.enabled", on_str: None, default_bool: true, default_str: None, producers: &["actuators:learn"] },
    ToggleSpec { name: "actuators.learn", key: "actuators.learn.enabled", on_str: None, default_bool: true, default_str: None, producers: &["actuators:learn"] },
    ToggleSpec { name: "actuators.repeat_ask", key: "actuators.repeat_ask.enabled", on_str: None, default_bool: true, default_str: None, producers: &["actuators:learn"] },
    ToggleSpec { name: "actuators.friction", key: "actuators.friction.enabled", on_str: None, default_bool: true, default_str: None, producers: &["actuators:learn"] },
    ToggleSpec { name: "actuators.compaction", key: "actuators.compaction.enabled", on_str: None, default_bool: true, default_str: None, producers: &["hooks:compaction"] },
];

pub(crate) const STORE_SUBDIRS: [&str; 6] = ["premises", "heuristics", "lexicon", "references", "priors", "constraints"];

pub(crate) fn read_api(store: &DecisionStore, path: &str, param: &str) -> Option<Result<Value, (u16, String)>> {
    let res = match path {
        "/api/owner/accounts" => read_accounts(store, param),
        "/api/owner/break-glass" => store.break_glass("read", Map::new()).map_err(|why| (503, why)),
        "/api/owner/burn/families" => read_burn_families(store),
        "/api/owner/capacity" => read_capacity(store, param),
        "/api/owner/codex-reset" => read_codex_reset(store, param),
        "/api/owner/config" => read_config(store, param),
        "/api/owner/force-move" => read_force_move(store, param),
        "/api/owner/friction/dial" => Ok(read_friction_dial(store)),
        "/api/owner/furlough" => Ok(read_furlough(store)),
        "/api/owner/homes" => Ok(read_homes(store)),
        "/api/owner/modules/pieces" => Ok(read_modules_pieces(store)),
        "/api/owner/piece" => read_piece(store, param),
        "/api/owner/reboot-plan" => read_reboot_plan(store),
        "/api/owner/skill" => read_skill(store, param),
        "/api/owner/store/review" => Ok(read_store_review(store)),
        "/api/owner/task/notes" => read_task_notes(store, param),
        "/api/owner/toggle" => read_toggle(store, param),
        _ => return None,
    };
    Some(res)
}

pub(crate) fn read_regular(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, String> {
    match read_cached_bounded_bytes(path, max_bytes) {
        Ok(arc) => Ok(Some(arc.to_vec())),
        Err(ReadError::NotFound) => Ok(None),
        Err(ReadError::TooLarge) => Err(format!("{} exceeds {max_bytes} byte limit", path.display())),
        Err(ReadError::Io(e)) if e.contains("not a regular file") => {
            Err(format!("{} is not a regular file", path.display()))
        }
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

pub(crate) fn read_json_opt(path: &Path, max_bytes: usize) -> Result<Option<(Value, Vec<u8>)>, String> {
    let Some(bytes) = read_regular(path, max_bytes)? else { return Ok(None) };
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} invalid JSON: {e}", path.display()))?;
    Ok(Some((val, bytes)))
}

pub(crate) fn read_settings_map(store: &DecisionStore) -> Result<Map<String, Value>, String> {
    let path = store.global_dir().join("settings.json");
    match read_json_opt(&path, store.max_bytes())? {
        None => Ok(Map::new()),
        Some((Value::Object(mut map), _)) => {
            fleetd_infra::settings_keyed::merge_shipped(&mut map, fleetd_infra::settings_read::shipped_fleet_json());
            Ok(map)
        }
        Some(_) => Err(format!("{} is not a JSON object", path.display())),
    }
}

pub(crate) fn now_epoch() -> i64 {
    UtcTimestamp::now().map_or(0, |t| t.unix_parts().0)
}

/// The zone a limit's end day reads in: `clock.zone`, the owner's clock, loaded from zoneinfo. A name zoneinfo cannot
/// load reads UTC, as every other reader of `clock.zone` does (`decisions::owner_zone`). This is the zone the cap word
/// is lifted at (`fleetd-actuators` tuning `read_cap_word` lifts at `zone.day_end`, zone from `clock.zone`), so the
/// form, its label and the answer after setting it name the same moment he reads the limit in.
pub(crate) fn cap_zone(store: &DecisionStore) -> Zone {
    let mut settings = ConsoleSettings::default();
    if let Ok(map) = read_settings_map(store) { settings.apply_overrides(&map); }
    crate::decisions::owner_zone(&settings)
}

/// The instant a cap word's end day (`YYYY-MM-DD`) ends on the owner's clock: the next local midnight in
/// [`cap_zone`], the moment `read_cap_word` lifts the word at. None when the day is no date, or its end leaves
/// years 0001-9999. One function gives that moment to the form, its label, the answer and the refusal alike.
pub(crate) fn cap_day_end(store: &DecisionStore, day: &str) -> Option<i64> {
    let (y, m, d) = fleetd_infra::time::parse_date(day)?;
    cap_zone(store).day_end(y, m, d)
}

pub(crate) fn cap_day_moment(store: &DecisionStore, day: &str) -> Option<String> {
    let zone = cap_zone(store);
    let (y, m, d) = fleetd_infra::time::parse_date(day)?;
    zone.day_end(y, m, d).map(|end| crate::look::moment_in(&zone, end as f64))
}

/// A moment on his own clock, "Dec 27, 5:30 PM", never a UTC stamp and never an hour zone he did not name.
pub(crate) fn format_utc_min(epoch: i64, zone: &Zone) -> String {
    UtcTimestamp::from_unix_parts(epoch, 0)
        .map_or_else(|| "at an unrecorded time".into(), |_| crate::look::moment_in(zone, epoch as f64))
}

/// A saved plan by the name he gave it: "Everything down", not its stored id. A preset he wrote by hand keeps its word.
pub(crate) fn reboot_plan_label(preset: &str) -> &str {
    REBOOT_PRESETS.iter().find(|p| p.0 == preset).map_or(preset, |p| p.1)
}

pub(crate) fn valid_word_token(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        && !s.contains("..")
}

fn s_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The inventory's rows by id and its revision. The inventory is stored as a map by short name (`fleet accounts set`; 28
/// members live), the id being the key; a list of rows that each carry an `id` is the older shape and reads the same.
pub(crate) fn load_accounts_state(store: &DecisionStore) -> Result<(BTreeMap<String, Value>, String), String> {
    load_accounts_doc(store).map(|(rows, rev, _)| (rows, rev))
}

/// `load_accounts_state` and whether the file holds its rows as a map (a writer gives back the shape it found).
pub(crate) fn load_accounts_doc(store: &DecisionStore) -> Result<(BTreeMap<String, Value>, String, bool), String> {
    let path = store.global_dir().join("accounts.json");
    let Some((doc, raw)) = read_json_opt(&path, store.max_bytes())? else {
        return Ok((BTreeMap::new(), "empty".to_owned(), false));
    };
    let digest = || hex_encode(&sha256(&[&raw]))[..16].to_owned();
    let no_rows = || "the accounts list answered no readable rows".to_owned();
    let (rows, rev) = match &doc {
        Value::Object(map) => {
            if let Some(u) = map.get("unreadable").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                return Err(format!("the accounts list does not read: {u}"));
            }
            let rev = map.get("revision").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(digest);
            (map.get("accounts").ok_or_else(no_rows)?, rev)
        }
        Value::Array(_) => (&doc, digest()),
        _ => return Err(no_rows()),
    };
    let mut by_id = BTreeMap::new();
    let is_map = match rows {
        Value::Object(map) => {
            for (id, item) in map.iter().filter(|(id, item)| !id.is_empty() && item.is_object()) {
                let mut row = item.clone();
                row.as_object_mut().into_iter().for_each(|o| { o.entry("id").or_insert_with(|| json!(id)); });
                by_id.insert(id.clone(), row);
            }
            true
        }
        Value::Array(list) => {
            for item in list {
                if let Some(id) = item.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    by_id.insert(id.to_owned(), item.clone());
                }
            }
            false
        }
        _ => return Err(no_rows()),
    };
    Ok((by_id, rev, is_map))
}

fn read_accounts(store: &DecisionStore, account_id: &str) -> Result<Value, (u16, String)> {
    let (rows, revision) = load_accounts_state(store).map_err(|e| (503, e))?;
    if !account_id.is_empty() && !rows.contains_key(account_id) {
        return Err((404, format!("no account {account_id} in the list")));
    }
    let src = rows.get(account_id).and_then(Value::as_object);
    let mut row = Map::new();
    for (key, _) in ACCOUNT_FIELDS {
        let val = match src.and_then(|o| o.get(key)) {
            None | Some(Value::Null) => Value::Null,
            Some(v @ (Value::Object(_) | Value::Array(_))) => Value::String(serde_json::to_string(v).unwrap_or_default()),
            Some(other) => other.clone(),
        };
        row.insert(key.to_owned(), val);
    }
    let fields: Vec<Value> = ACCOUNT_FIELDS.iter().map(|(k, l)| json!([k, l])).collect();
    Ok(json!({"id": account_id, "row": row, "revision": revision, "editable": true, "reason": Value::Null, "fields": fields}))
}

pub(crate) fn burn_family_names(store: &DecisionStore) -> Result<BTreeSet<String>, String> {
    let mut names = BTreeSet::new();
    let pace_path = store.global_dir().join(".state/even-pace.json");
    if let Some((doc, _)) = read_json_opt(&pace_path, store.max_bytes())? {
        for p in doc.get("pools").and_then(Value::as_array).into_iter().flatten() {
            if let Some(f) = p.get("family").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                names.insert(f.to_owned());
            }
        }
    }
    let decl_path = store.global_dir().join(".state/burn-declarations.json");
    if let Some((doc, _)) = read_json_opt(&decl_path, store.max_bytes())? {
        for k in doc.get("families").and_then(Value::as_object).into_iter().flatten().map(|(k, _)| k) {
            if !k.is_empty() { names.insert(k.clone()); }
        }
    }
    Ok(names)
}

fn read_burn_families(store: &DecisionStore) -> Result<Value, (u16, String)> {
    let names = burn_family_names(store).map_err(|e| (503, e))?;
    Ok(json!({ "families": names.into_iter().collect::<Vec<_>>() }))
}

/// The width a seat's own -1 word ("uncapped") stands for at the spawn door: `subagent_cap.declared_uncapped_width` from the
/// settings map already read, else the shipped catalog default (12). The same law fleetd-planner's `Inputs::word_width`
/// reads for the door and `capacity set`; this door cannot depend on that crate, so it reads the key itself.
fn uncapped_width(settings: &Map<String, Value>) -> Option<i64> {
    const KEY: &str = "subagent_cap.declared_uncapped_width";
    // A setting that is present but no count is UNREAD (the door's own `as_u64` read), never the shipped default as if set
    // and never the malformed number itself: only an absent key falls to the catalog.
    if let Some(v) = settings.get(KEY) {
        return v.as_u64().and_then(|n| i64::try_from(n).ok());
    }
    // Else the shipped catalog's default (12): the same key fleetd-planner's Settings reads when no override saved it.
    fleetd_store::settings::catalog::Catalog::shipped_fleet_arc()
        .default_of(KEY)
        .and_then(|v| val::to_serde(v).as_u64())
        .and_then(|n| i64::try_from(n).ok())
}

fn parse_word_cap(words: &[String], name: &str, now_s: i64, uncapped: Option<i64>, zone: &Zone) -> Option<(Option<i64>, String, bool)> {
    for word in words {
        let Some((head, rest)) = word.split_once('=') else { continue };
        if head != name { continue; }
        let mut parts = rest.split(':');
        let Ok(n) = parts.next().unwrap_or("").parse::<i64>() else { continue };
        let mut expired = false;
        let mut malformed = false;
        for clause in parts {
            if let Some((k, day)) = clause.split_once('=') {
                if matches!(k, "valid_until" | "until") {
                    match fleetd_infra::time::parse_date(day) {
                        Some((y, m, d)) => match zone.day_end(y, m, d) {
                            Some(end) => expired |= now_s >= end,
                            None => malformed = true,
                        },
                        None => malformed = true,
                    }
                }
            }
        }
        // A -1 word is the width the door admits at, not an unread cap: null reads as "not checked" downstream.
        if !expired { return Some((if n < 0 { uncapped } else { Some(n) }, word.clone(), malformed)); }
    }
    None
}

pub(crate) fn read_capacity(store: &DecisionStore, name: &str) -> Result<Value, (u16, String)> {
    if !valid_word_token(name) {
        return Err((400, "name must be one exact seat or family token".into()));
    }
    let settings = read_settings_map(store).map_err(|e| (503, e))?;
    let words: Vec<String> = settings.get("subagent_cap.by_family").and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let default_cap = settings.get("subagent_cap.default").and_then(Value::as_i64).unwrap_or(1);
    let uncapped = uncapped_width(&settings);
    let own: Vec<&String> = words.iter().filter(|w| w.split_once('=').is_some_and(|(h, _)| h == name)).collect();
    let now_s = now_epoch();
    let read = |path: std::path::PathBuf| read_json_opt(&path, store.max_bytes()).map(|doc| doc.map(|(doc, _)| doc)).map_err(|e| (503, e));
    let seat = read(store.state_root().join("seats").join(format!("{name}.json")))?;
    let family = seat.as_ref().and_then(|doc| doc["family"].as_str()).filter(|f| !f.is_empty()).unwrap_or(name);
    let zone = cap_zone(store);
    let word = |of: &str| parse_word_cap(&words, of, now_s, uncapped, &zone);
    // A malformed word still caps at its head (the actuator and the door both do), and the page tells it as such,
    // in the actuator's own word (`resolve_value` appends ", word MALFORMED").
    let said = |word: String, malformed: bool, lead: String| {
        let source = format!("{lead} ({word})");
        if malformed { format!("{source}, word MALFORMED") } else { source }
    };
    let by_name = || word(name).map(|(limit, word, malformed)| (limit, said(word, malformed, "subagent_cap.by_family".to_owned())));
    let card = read(store.global_dir().join("seat-catalog.json"))?.and_then(|doc| doc["families"][family]["max_subagents"].as_i64());
    let (limit, source) = by_name().filter(|_| seat.is_some())
        .or_else(|| card.map(|n| (Some(n), format!("the card of {family}"))))
        .or_else(by_name)
        .or_else(|| word(family).map(|(limit, word, malformed)| (limit, said(word, malformed, format!("family {family} via subagent_cap.by_family")))))
        .unwrap_or_else(|| (Some(default_cap), format!("subagent_cap.default={default_cap}")));
    // What the door gives this agent now, as its own record of free places has it.
    let slots = read(store.global_dir().join(".state").join(format!("stopguard-slots-{name}.json"))).ok().flatten();
    let now = slots.filter(|_| seat.is_some()).filter(|m| m["at"].as_f64().is_some_and(|at| now_s as f64 - at < 300.0)).map(|m| m["effective"].clone());
    let version = json!([own, limit, source]).to_string();
    Ok(json!({"name": name, "limit": limit, "source": source, "word": own.first(), "now": now, "version": version}))
}

pub(crate) fn codex_member_id(rec: &Map<String, Value>) -> String {
    let raw = if let Some(aid) = rec.get("account_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        format!("account\0{aid}\0user\0{}", rec.get("user_id").and_then(Value::as_str).unwrap_or(""))
    } else {
        format!("file\0{}", rec.get("file").and_then(Value::as_str).unwrap_or(""))
    };
    hex_encode(&sha256(&[raw.as_bytes()]))[..MEMBER_ID_LEN].to_owned()
}

pub(crate) fn masked_label(value: &str, mask: impl FnOnce(&str, &str) -> bool) -> String {
    match value.split_once('@') {
        Some((local, domain)) if mask(local, domain) => format!("{}\u{2026}@{domain}", local.chars().next().unwrap_or('?')),
        _ => value.to_owned(),
    }
}

pub(crate) fn mask_dotted_email(value: &str) -> String { masked_label(value, |_, domain| domain.contains('.')) }

pub(crate) fn find_codex_member(store: &DecisionStore, key: &str) -> Result<Option<Map<String, Value>>, String> {
    if key.len() != MEMBER_ID_LEN || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let state_path = store.global_dir().join("codex/state.json");
    let Some((state_doc, _)) = read_json_opt(&state_path, store.max_bytes())? else { return Ok(None) };
    let members: Vec<&Map<String, Value>> = match state_doc.get("members") {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_object).collect(),
        Some(Value::Object(m)) => m.values().filter_map(Value::as_object).collect(),
        _ => Vec::new(),
    };
    Ok(members.into_iter().find(|m| {
        m.get("disabled").and_then(Value::as_bool) != Some(true)
            && matches!(m.get("type").and_then(Value::as_str), None | Some("codex"))
            && codex_member_id(m) == key
    }).cloned())
}

fn read_codex_reset(store: &DecisionStore, key: &str) -> Result<Value, (u16, String)> {
    let Some(member) = find_codex_member(store, key).map_err(|e| (503, e))? else {
        return Err((404, "this pooled Codex member is not available for an owner reset".into()));
    };
    let budget_path = store.global_dir().join(".state/codex-pool-budget.json");
    let Some((budget_doc, _)) = read_json_opt(&budget_path, store.max_bytes()).map_err(|e| (503, e))? else {
        return Err((409, "no current reset inventory for this pooled Codex member".into()));
    };
    let Some(rows) = budget_doc.get("rows").and_then(Value::as_array) else {
        return Err((409, "no current reset inventory for this pooled Codex member".into()));
    };
    let matching: Vec<&Map<String, Value>> = rows.iter().filter_map(Value::as_object).filter(|r| codex_member_id(r) == key).collect();
    let (balance, why) = match matching.len() {
        0 => (Value::Null, Value::String("no matching banked-reset reading".into())),
        1 => match matching[0].get("reset_credits").and_then(Value::as_object).and_then(|rc| rc.get("available")).and_then(Value::as_i64) {
            Some(n) => (json!({"available": n}), Value::Null),
            None => (Value::Null, Value::String("no matching banked-reset reading".into())),
        },
        _ => (Value::Null, Value::String("more than one reading names this member".into())),
    };
    let raw_label = member.get("email").or_else(|| member.get("label")).or_else(|| member.get("file"))
        .and_then(Value::as_str).unwrap_or(key);
    Ok(json!({"label": mask_dotted_email(raw_label), "member": key, "balance": balance, "why": why}))
}

pub(crate) fn has_parent_dir(p: &Path) -> bool {
    p.components().any(|c| matches!(c, Component::ParentDir))
}

fn is_under_run_dir(root: &Path, path: &Path) -> bool {
    path.starts_with(root.join("run"))
}

pub(crate) fn fleet_home_root(store: &DecisionStore) -> Option<&Path> {
    if store.global_dir().file_name().and_then(|n| n.to_str()) != Some("_global") {
        return None;
    }
    store
        .global_dir()
        .parent()
        .filter(|d| !d.as_os_str().is_empty() && d.parent().is_some())
}

pub(crate) fn is_project_modules_json(store: &DecisionStore, path: &Path) -> bool {
    if path.file_name().and_then(|n| n.to_str()) != Some("modules.json") { return false; }
    let Some(parent) = path.parent() else { return false };
    let project = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if project.is_empty() || project.starts_with('.') || project == "_global" {
        return false;
    }
    [Some(store.state_root()), fleet_home_root(store)]
        .into_iter()
        .flatten()
        .any(|root| {
            parent.parent() == Some(root)
                || fs::canonicalize(root)
                    .ok()
                    .is_some_and(|canon| parent.parent() == Some(canon.as_path()))
        })
}

pub(crate) fn resolve_estate_config_path(
    store: &DecisionStore,
    raw_path: &str,
    verb: &str,
    empty_msg: &str,
) -> Result<(PathBuf, PathBuf, &'static str), (u16, String)> {
    let t = raw_path.trim();
    if t.is_empty() || t.len() > 4096 || t.contains(['\n', '\r', '\0']) || t.starts_with('-') || !t.starts_with('/') {
        return Err((400, empty_msg.into()));
    }
    let path = PathBuf::from(t);
    if has_parent_dir(&path) { return Err((400, format!("{verb}: relative traversal is refused"))); }
    let Some(kind) = config_kind(&path) else { return Err((400, format!("{verb}: path is not a recognized config file"))) };
    if is_secret_filename(&path) { return Err((400, format!("{verb}: credential or secret files are refused"))); }
    let roots = [Some(store.state_root()), Some(store.global_dir()), fleet_home_root(store)];
    if !roots.into_iter().flatten().any(|r| path.starts_with(r)) {
        return Err((400, format!("{verb}: path is outside the fleet estate")));
    }
    if roots.into_iter().flatten().any(|r| is_under_run_dir(r, &path)) {
        return Err((400, format!("{verb}: runtime auth files are refused")));
    }
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err((400, format!("{verb}: {} does not exist", path.display()))),
        Err(e) => return Err((400, format!("{verb}: {e}"))),
    };
    if meta.file_type().is_symlink() {
        return Err((400, format!("{verb}: symlink config paths are refused")));
    }
    let canon = fs::canonicalize(&path).map_err(|e| (400, format!("{verb}: {e}")))?;
    let canon_roots: Vec<PathBuf> = roots
        .into_iter()
        .flatten()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect();
    if !canon_roots.iter().any(|r| canon.starts_with(r)) {
        return Err((400, format!("{verb}: path escapes the fleet estate")));
    }
    if canon_roots.iter().any(|r| is_under_run_dir(r, &canon))
        || is_secret_filename(&canon)
        || config_kind(&canon).is_none()
    {
        return Err((400, format!("{verb}: credential or secret files are refused")));
    }
    Ok((path, canon, kind))
}

/// The config writer's backups dir — `owner_web.config_backups_dir`, `~` the fleet home's user as a seat's start and `fleet configs edit` resolve it — the one dir whose `.write-<hash>.lock` every writer of a file takes.
pub(crate) fn config_backups_dir(store: &DecisionStore) -> PathBuf {
    const DEFAULT: &str = "~/.cache/fleet/config-backups";
    let raw = read_settings_map(store)
        .ok()
        .and_then(|map| {
            map.get("owner_web.config_backups_dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned)
        })
        .filter(|word| !word.is_empty())
        .unwrap_or_else(|| DEFAULT.to_owned());
    configwrite::expand_path(&raw, fleet_home_root(store).and_then(Path::parent))
}

pub(crate) fn read_config_backups(store: &DecisionStore, display_path: &str, canon_path: &Path) -> Vec<Value> {
    let canon_str = canon_path.display().to_string();
    let legacy = store.global_dir().join("config-backups");
    let mut dirs = vec![config_backups_dir(store)];
    if legacy != dirs[0] {
        dirs.push(legacy);
    }
    let mut seen = HashSet::new();
    let mut found: Vec<(String, Option<i64>, Value)> = Vec::new();
    for base in dirs {
        let Ok(entries) = fs::read_dir(&base) else { continue };
        let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".orig")).collect();
        names.sort_by(|a, b| b.cmp(a));
        for name in names {
            let Ok(Some((doc, _))) = read_json_opt(&base.join(&name), 65_536) else { continue };
            let orig = doc.get("orig").and_then(Value::as_str).unwrap_or("");
            // Writers name the file as they reached it; the same file under another spelling
            // still counts when it still stands at the canon path.
            let same = orig == display_path
                || orig == canon_str
                || (Path::new(orig).file_name() == canon_path.file_name()
                    && fs::canonicalize(orig).ok().as_deref() == Some(canon_path));
            if !same { continue; }
            let stamp = name.split("__").next().unwrap_or("").split('-').next().unwrap_or("");
            let when = (stamp.len() >= 13 && stamp.is_ascii()).then(|| {
                let second = stamp.get(13..15).unwrap_or("00");
                UtcTimestamp::parse_rfc3339(&format!("{}-{}-{}T{}:{}:{second}Z", &stamp[0..4], &stamp[4..6], &stamp[6..8], &stamp[9..11], &stamp[11..13]))
            }).flatten().map(|at| at.unix_parts().0);
            let backup = base.join(name.trim_end_matches(".orig"));
            if !seen.insert(backup.clone()) { continue; }
            let row = json!({"backup": backup.display().to_string(), "at": stamp});
            found.push((name, when, row));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.truncate(CONFIG_BACKUPS_SHOWN);
    // Said on his clock, as the rest of the console says a time; seconds only where two would read the same.
    let mut settings = ConsoleSettings::default();
    if let Ok((Value::Object(map), _)) = read_json_document(&store.global_dir().join("settings.json"), 4 << 20) { settings.apply_overrides(&map); }
    let zone = crate::render::display_zone(&settings);
    let today = zone.date_at(UtcTimestamp::now().map_or(0, |t| t.unix_parts().0));
    let said = |t: i64| format!("{} {}", zone.day_clock(t, today), zone.abbr_at(t));
    let minutes: Vec<Option<String>> = found.iter().map(|(_, when, _)| when.map(said)).collect();
    found.into_iter().enumerate().map(|(i, (_, when, mut row))| {
        if let (Some(t), Some(text)) = (when, minutes[i].as_deref()) {
            let twice = minutes.iter().filter(|m| m.as_deref() == Some(text)).count() > 1;
            let clock = if twice { format!(":{:02} ", t.rem_euclid(60)) } else { " ".to_owned() };
            row["at"] = Value::from(text.replacen(" AM ", &format!("{clock}AM "), 1).replacen(" PM ", &format!("{clock}PM "), 1));
        }
        row
    }).collect()
}

fn read_config(store: &DecisionStore, raw_path: &str) -> Result<Value, (u16, String)> {
    let (path, canon, kind) = resolve_estate_config_path(
        store,
        raw_path,
        "Not opened",
        "say which file: its full path as Configs lists it",
    )?;
    let got = configwrite::read(&canon).map_err(|e| (400, format!("Not opened: {}", e.message)))?;
    if !got.exists {
        return Err((400, format!("Not opened: {} does not exist", path.display())));
    }
    let path_str = path.display().to_string();
    let (editable, reason) = if is_project_modules_json(store, &path) || is_project_modules_json(store, &canon) {
        (false, "fleet's per-project module config; use `fleet modules apply` for its schema and change log")
    } else if got.newline == configwrite::Newline::Mixed {
        (false, "a file with mixed newline styles is read only")
    } else { (true, "") };
    Ok(json!({"path": path_str, "type": kind, "editable": editable, "reason": reason, "content": got.content,
        "revision": got.revision, "backups": read_config_backups(store, &path_str, &canon)}))
}

/// The row as duty 8 reads it, live or closed; None when no ledger holds it.
pub(crate) fn show_task(store: &DecisionStore, rid: &str) -> Result<Option<Value>, String> {
    let op = store.ops().ok_or("the task record is not connected to this console")?;
    let digits = rid.strip_prefix('#').unwrap_or(rid);
    let id = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) { format!("task/{digits}") } else { rid.to_owned() };
    let verb = crate::live::task_verb(op, "task.show", &[&id, "--json"])?;
    if verb.exit == 1 { return Ok(None); }
    crate::live::verb_json(&verb).map(Some)
}

fn read_force_move(store: &DecisionStore, row: &str) -> Result<Value, (u16, String)> {
    let rid = row.trim();
    if rid.is_empty() { return Err((400, "name the row".into())); }
    let task = match show_task(store, rid) {
        Ok(Some(task)) => task,
        Ok(None) => return Err((404, format!("Not read: no such task {rid}"))),
        Err(why) => return Err((503, format!("Not read: {why}"))),
    };
    let claimed = task.get("refs").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).find(|r| r.starts_with("claimed:")).map(|s| json!(s)).unwrap_or(Value::Null);
    Ok(json!({"row": task.get("id").and_then(Value::as_str).unwrap_or(rid),
        "owner": task.get("owner").cloned().unwrap_or(Value::Null), "claimed": claimed,
        "state": task.get("state").cloned().unwrap_or(Value::Null)}))
}

pub(crate) fn read_friction_dial(store: &DecisionStore) -> Value {
    let mut out = json!({"value": DIAL_DEFAULT, "default": DIAL_DEFAULT, "min": DIAL_MIN, "max": DIAL_MAX, "authored": false, "by": "", "ts": Value::Null, "problem": Value::Null});
    let doc = match read_json_opt(&store.global_dir().join("registry-authored.json"), store.max_bytes()) {
        Ok(None) => return out,
        Ok(Some((Value::Object(m), _))) => m,
        Ok(Some(_)) | Err(_) => {
            out["problem"] = json!(format!("The saved settings could not be read, so the default of {DIAL_DEFAULT} is in use."));
            return out;
        }
    };
    let Some(host) = doc.get("host") else { return out };
    let Some(host_obj) = host.as_object() else {
        out["problem"] = json!(format!("The saved settings could not be read, so the default of {DIAL_DEFAULT} is in use."));
        return out;
    };
    let Some(said) = host_obj.get(DIAL_KEY) else { return out };
    let Some((obj, v)) = said.as_object().and_then(|o| o.get("value").and_then(Value::as_i64).filter(|&v| (DIAL_MIN..=DIAL_MAX).contains(&v)).map(|v| (o, v))) else {
        out["problem"] = json!(format!("The saved number was not a whole number from {DIAL_MIN} to {DIAL_MAX}, so the default of {DIAL_DEFAULT} is in use. Setting it again replaces it."));
        return out;
    };
    out["value"] = json!(v);
    out["authored"] = json!(true);
    out["by"] = json!(obj.get("by").and_then(Value::as_str).unwrap_or(""));
    out["ts"] = obj.get("ts").and_then(Value::as_i64).map_or(Value::Null, Value::from);
    out
}

pub(crate) fn sorted_json_paths(dir: &Path, skip_latest: bool) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("{} unreadable: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| {
        p.extension().is_some_and(|x| x == "json")
            && (!skip_latest || p.file_name().and_then(|n| n.to_str()) != Some("latest.json"))
    }).collect();
    paths.sort();
    Ok(paths)
}

fn read_furlough(store: &DecisionStore) -> Value {
    let (now_s, mut seats, mut epochs) = (now_epoch(), Vec::new(), Vec::new());
    let furloughs = crate::seat_rest::import_legacy(store, now_s as f64)
        .and_then(|_| crate::seat_rest::live_furloughs(store.global_dir(), now_s as f64));
    match furloughs {
        Ok(recs) => seats.extend(recs.into_iter().map(|r| json!({"seat": r.seat, "because": r.because, "by": r.by, "since": r.at, "until": r.until}))),
        Err(why) => return json!({"state": "unknown", "why": why}),
    }
    let mdir = store.global_dir().join("drain-manifests");
    if mdir.exists() {
        let Ok(paths) = sorted_json_paths(&mdir, true) else { return json!({"state": "unknown", "why": "drain-manifests unreadable"}) };
        for p in paths {
            let Ok(Some((m, _))) = read_json_opt(&p, store.max_bytes()) else { continue };
            if s_of(&m, "kind") != "furlough" { continue; }
            let live = !m.get("woken_at").is_some_and(|v| !v.is_null()) && !m.get("until").and_then(Value::as_i64).is_some_and(|u| u <= now_s);
            let members: Vec<Value> = m.get("members").and_then(Value::as_array).into_iter().flatten()
                .filter_map(|x| x.get("seat").and_then(Value::as_str).map(|s| json!(s))).collect();
            let g = |k: &str| m.get(k).cloned().unwrap_or(Value::Null);
            epochs.push(json!({"epoch": g("epoch"), "at": g("at"), "until": g("until"), "because": g("because"), "scope": g("scope"),
                "triggers": m.get("triggers").cloned().unwrap_or_else(|| json!([])), "members": members,
                "recalls": m.get("recalls").cloned().unwrap_or_else(|| json!([])), "woken_at": g("woken_at"), "live": live}));
        }
    }
    json!({"state": "ok", "seats": seats, "epochs": epochs, "live_why": Value::Null})
}

pub(crate) fn inspect_home_auth(dir: &Path, provider: &str, max_bytes: usize) -> (bool, Option<String>) {
    let cred_name = if provider == "claude" { ".credentials.json" } else { "auth.json" };
    let Ok(Some((doc, _))) = read_json_opt(&dir.join(cred_name), max_bytes) else { return (false, None) };
    let identity = doc.get("email").or_else(|| doc.get("account_email")).or_else(|| doc.get("identity"))
        .and_then(Value::as_str).filter(|s| !s.is_empty()).map(mask_dotted_email);
    (true, identity)
}

fn home_row(name: &str, provider: &str, path: &Path, aliases: Vec<String>, authed: bool, identity: Option<String>, archived: bool) -> Value {
    json!({"name": name, "provider": provider, "path": path.display().to_string(), "default": false, "aliases": aliases, "authed": authed, "identity": identity, "canonical": true, "live_pids": [], "archived": archived})
}

fn read_homes(store: &DecisionStore) -> Value {
    let (mut rows, mut broken, mut archived) = (Vec::new(), Vec::new(), Vec::new());
    for (provider, root) in [("claude", store.state_root().join("claude-homes")), ("codex", store.state_root().join("codex-homes"))] {
        if !root.exists() { continue; }
        let Ok(entries) = fs::read_dir(&root) else { return json!({"unavailable": true}) };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        let mut aliases: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        let mut reals = Vec::new();
        for p in paths {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_owned();
            if name == ".archive" {
                if let Ok(ae) = fs::read_dir(&p) {
                    let mut apaths: Vec<PathBuf> = ae.flatten().map(|e| e.path()).collect();
                    apaths.sort();
                    for ap in apaths {
                        if fs::symlink_metadata(&ap).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
                            let aname = ap.file_name().and_then(|n| n.to_str()).unwrap_or("");
                            let (authed, id) = inspect_home_auth(&ap, provider, store.max_bytes());
                            archived.push(home_row(aname, provider, &ap, Vec::new(), authed, id, true));
                        }
                    }
                }
                continue;
            }
            if name.starts_with('.') { continue; }
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.file_type().is_symlink() {
                if let Ok(target_real) = fs::canonicalize(&p) {
                    if target_real.is_dir() { aliases.entry(target_real).or_default().push(name); continue; }
                }
                let target = fs::read_link(&p).map(|t| t.display().to_string()).unwrap_or_default();
                broken.push(json!({"name": name, "provider": provider, "path": p.display().to_string(), "broken_alias": true, "target": target, "archived": false}));
            } else if meta.is_dir() {
                reals.push(p);
            }
        }
        for p in reals {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let real = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            let (authed, id) = inspect_home_auth(&p, provider, store.max_bytes());
            let mut al = aliases.remove(&real).unwrap_or_default();
            al.sort();
            rows.push(home_row(name, provider, &p, al, authed, id, false));
        }
    }
    rows.extend(broken);
    rows.extend(archived);
    Value::Array(rows)
}

pub(crate) fn load_pieces_table(store: &DecisionStore) -> Result<Map<String, Value>, String> {
    match read_json_opt(&store.global_dir().join("pieces.json"), store.max_bytes())? {
        None => Ok(Map::new()),
        Some((Value::Object(mut m), _)) => match m.remove("pieces") {
            Some(Value::Object(pieces)) => Ok(pieces),
            None => Ok(m),
            _ => Err("pieces.json pieces field is not an object".into()),
        },
        Some(_) => Err("pieces.json is not a JSON object".into()),
    }
}

pub(crate) fn load_pieces_off(store: &DecisionStore) -> Result<Map<String, Value>, String> {
    match read_json_opt(&store.global_dir().join("pieces/off.json"), store.max_bytes())? {
        None => Ok(Map::new()),
        Some((Value::Object(m), _)) => Ok(m),
        Some(_) => Err("pieces/off.json is not a JSON object".into()),
    }
}

fn read_modules_pieces(store: &DecisionStore) -> Value {
    let pieces_map = match load_pieces_table(store) { Ok(m) => m, Err(why) => return json!({"unavailable": true, "reason": why}) };
    let off = match load_pieces_off(store) { Ok(m) => m, Err(why) => return json!({"unavailable": true, "reason": why}) };
    let settings = match read_settings_map(store) { Ok(m) => m, Err(why) => return json!({"unavailable": true, "reason": why}) };
    let mut core_set: BTreeSet<String> = settings.get("modules.core").and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    for (id, row) in &pieces_map {
        if s_of(row, "kind") == "foundation" { core_set.insert(id.clone()); }
    }
    let cards: Vec<Value> = pieces_map.iter().map(|(id, row)| {
        let is_core = core_set.contains(id);
        let state = if off.contains_key(id) { "off" } else { "on" };
        // A piece that is one guard and nothing more is pressed on the Guards page.
        let guard = row.pointer("/members/judge.rungs").is_some() && row.get("routes").and_then(Value::as_array).is_none_or(Vec::is_empty);
        json!({"id": id, "state": state, "summary": s_of(row, "doc"), "core": is_core, "switchable": !is_core, "guard": guard,
            "why": if is_core { Value::String("core, always on".into()) } else { Value::Null }})
    }).collect();
    let mut presets = Map::new();
    for word in settings.get("modules.presets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if let Some((pname, spec)) = word.split_once('=') {
            let targets: Map<String, Value> = spec.split(',').filter_map(|p| p.split_once(':'))
                .map(|(k, v)| (k.trim().to_owned(), Value::String(v.trim().to_owned()))).collect();
            presets.insert(pname.trim().to_owned(), Value::Object(targets));
        }
    }
    let loo = match read_json_opt(&store.global_dir().join(".state/modules-loo.json"), store.max_bytes()) {
        Ok(Some((v, _))) => v,
        Ok(None) => json!({"state": "idle"}),
        Err(why) => return json!({"unavailable": true, "reason": why}),
    };
    json!({
        "schema": 1, "pieces": cards, "core": core_set.into_iter().collect::<Vec<_>>(),
        "core_setting": "modules.core", "presets": presets, "presets_setting": "modules.presets",
        "loo": loo, "modes": ["single", "cumulative"], "results": ["ok", "degraded", "broken"], "reasons": [],
    })
}

fn read_piece(store: &DecisionStore, name: &str) -> Result<Value, (u16, String)> {
    let pieces_map = load_pieces_table(store).map_err(|e| (503, e))?;
    let Some(row) = pieces_map.get(name).and_then(Value::as_object) else {
        return Err((404, format!("{name} is not a piece")));
    };
    let off = load_pieces_off(store).map_err(|e| (503, e))?;
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("plug-in");
    let doc = row.get("doc").and_then(Value::as_str).unwrap_or("");
    let installed = !off.contains_key(name);
    let run = off.get(name).and_then(Value::as_object).and_then(|o| o.get("run")).cloned().unwrap_or(Value::Null);
    let (mut plan, mut refused) = (Vec::new(), Value::Null);
    if kind == "foundation" {
        refused = Value::String(format!("Not at this door: {name} is a foundation piece"));
    } else if installed {
        let deps: Vec<&str> = pieces_map.iter()
            .filter(|(o, r)| o.as_str() != name && !off.contains_key(o.as_str())
                && r.get("needs").and_then(Value::as_array).is_some_and(|n| n.iter().any(|x| x.as_str() == Some(name))))
            .map(|(o, _)| o.as_str()).collect();
        if !deps.is_empty() {
            refused = Value::String(format!("Not at this door: needed by {}", deps.join(", ")));
        } else {
            plan.push(format!("mark {name} off in pieces/off.json"));
            for r in row.get("routes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                plan.push(format!("disable verb route: {r}"));
            }
            for p in row.get("settings").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                plan.push(format!("revert settings prefix: {p}"));
            }
        }
    } else {
        let missing: Vec<&str> = row.get("needs").and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).filter(|n| off.contains_key(*n)).collect();
        if !missing.is_empty() {
            refused = Value::String(format!("Not at this door: requires {} to be installed first", missing.join(", ")));
        } else {
            plan.push(format!("undo: restore {name} from run {}", run.as_str().unwrap_or("unknown")));
            plan.push(format!("undo: remove {name} from pieces/off.json"));
        }
    }
    Ok(json!({"name": name, "kind": kind, "doc": doc, "installed": installed, "run": run, "plan": plan, "refused": refused}))
}

pub(crate) fn validate_reboot_plan(plan: &Value) -> Result<&Map<String, Value>, String> {
    let Some(obj) = plan.as_object() else { return Err("the reboot plan is not a v1 plan".into()) };
    if obj.get("v").and_then(Value::as_i64) != Some(1) { return Err("the reboot plan is not a v1 plan".into()); }
    if !matches!(obj.get("others").and_then(Value::as_str), Some("resume" | "idle" | "down")) {
        return Err("reboot plan seat choices are UNKNOWN".into());
    }
    let Some(seats) = obj.get("seats").and_then(Value::as_object) else {
        return Err("reboot plan seat choices are UNKNOWN".into());
    };
    let mut folded = HashSet::new();
    for (s, c) in seats {
        if s.is_empty() || s.trim() != s || !matches!(c.as_str(), Some("resume" | "idle" | "down")) {
            return Err("reboot plan seat choices are UNKNOWN".into());
        }
        if !folded.insert(s.to_ascii_lowercase()) { return Err("reboot plan repeats a seat identity".into()); }
    }
    match obj.get("used_at") {
        None | Some(Value::Null) => {
            if obj.get("used_epoch").is_some_and(|v| !v.is_null()) || obj.get("used_boot").is_some_and(|v| !v.is_null()) {
                return Err("reboot plan consumption stamp is incomplete".into());
            }
        }
        Some(v) => {
            let ok = v.as_f64().is_some_and(|n| n.is_finite() && n > 0.0)
                && obj.get("used_epoch").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
                && obj.get("used_boot").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
            if !ok { return Err("reboot plan consumption custody is UNKNOWN".into()); }
        }
    }
    Ok(obj)
}

fn reboot_record_line(plan: Option<&Map<String, Value>>, zone: &Zone) -> String {
    let Some(plan) = plan else {
        return "No plan is saved. After a restart every agent that was up comes back as it was.".into();
    };
    let preset = plan.get("preset").and_then(Value::as_str).unwrap_or("unknown");
    let plabel = reboot_plan_label(preset);
    let edited = if plan.get("edited").and_then(Value::as_bool) == Some(true) { " (edited)" } else { "" };
    let at = |key: &str| plan.get(key).and_then(Value::as_f64).map(|s| s as i64);
    let saved = at("saved_at").map_or_else(|| "at an unrecorded time".into(), |t| format_utc_min(t, zone));
    let by = plan.get("by").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("an unrecorded writer");
    let when = format!("{plabel}{edited}, saved {saved} by {by}");
    if let Some(used_at) = at("used_at") {
        return format!("No plan is saved. The last plan ({when}) already ran at {}.", format_utc_min(used_at, zone));
    }
    let seats = plan.get("seats").and_then(Value::as_object);
    let mut parts = Vec::new();
    // The count leads, so the verbs read with it: "3 agents come back and go on", "1 agent comes back and goes on".
    for (choice, one, many) in [("resume", "comes back and goes on", "come back and go on"), ("idle", "comes back and waits", "come back and wait"), ("down", "stays down", "stay down")] {
        let mut names: Vec<&str> = seats.into_iter().flatten().filter(|(_, v)| v.as_str() == Some(choice)).map(|(k, _)| k.as_str()).collect();
        names.sort_unstable();
        if !names.is_empty() { parts.push(format!("{} {} ({})", names.len(), if names.len() == 1 { one } else { many }, names.join(", "))); }
    }
    let joined = if parts.is_empty() { "no agents listed".into() } else { parts.join("; ") };
    let others = if plan.get("others").and_then(Value::as_str) == Some("down") { "stay down" } else { "come back as they are" };
    format!("Next restart: {when}. {joined}. Agents not listed {others}. Only an agent that is up before the restart can come back.")
}

/// The agents the next-restart card has to choose for: every record of the state root's `seats` folder, each by its own name, its project as the record names it and its state as the Agents page says it, and none that `set_aside_word` calls archived or retired.
pub(crate) fn reboot_agents(store: &DecisionStore) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(store.state_root().join("seats")) else { return Vec::new() };
    let mut rows: Vec<Value> = entries.flatten().filter_map(|e| {
        let seat = fleetd_infra::seat_name::record_of(e.file_name().to_str()?)?.to_owned();
        if crate::owner_writes_b2::set_aside_word(store.global_dir(), store.state_root(), &seat).is_some() { return None; }
        let record = read_json_opt(&e.path(), store.max_bytes()).ok().flatten().map(|(doc, _)| doc).unwrap_or(Value::Null);
        Some(json!({
            "seat": seat,
            "project": record.get("project").and_then(Value::as_str).unwrap_or(""),
            "state": crate::pages_people_trace::state_of(&record),
        }))
    }).collect();
    rows.sort_by(|a, b| a["seat"].as_str().unwrap_or("").cmp(b["seat"].as_str().unwrap_or("")));
    rows
}

/// What each preset fills the card with: `as-is` brings every agent back as it is, `down` leaves every one down, and
/// `leads` brings back the agents the projects name as their lead and leaves the rest down.
fn reboot_fills(store: &DecisionStore, rows: &[Value]) -> Map<String, Value> {
    let projects: BTreeSet<&str> = rows.iter().filter_map(|r| r["project"].as_str()).filter(|p| !p.is_empty()).collect();
    let leads = crate::projects::leads(store.global_dir(), &projects);
    let seats = rows.iter().filter_map(|r| r["seat"].as_str()).map(str::to_owned).collect::<Vec<String>>();
    let all = |choice: &str| Value::Object(seats.iter().map(|s| (s.clone(), json!(choice))).collect());
    let mut fills = Map::new();
    fills.insert("as-is".into(), all("resume"));
    fills.insert("down".into(), all("down"));
    fills.insert("leads".into(), Value::Object(seats.into_iter().map(|s| {
        let lead = leads.iter().any(|l| l.eq_ignore_ascii_case(&s));
        (s, json!(if lead { "resume" } else { "down" }))
    }).collect()));
    fills
}

fn read_reboot_plan(store: &DecisionStore) -> Result<Value, (u16, String)> {
    let parsed = match read_json_opt(&store.global_dir().join("reboot-plan.json"), store.max_bytes()) {
        Ok(None) => None,
        Ok(Some((Value::Null, _))) => return Err((503, "Not read: the reboot plan is null, not absent".into())),
        Ok(Some((val, _))) => Some(val),
        Err(why) => return Err((503, format!("Not read: {why}"))),
    };
    let valid_plan = match &parsed {
        None => None,
        Some(v) => Some(validate_reboot_plan(v).map_err(|e| (503, format!("Not read: {e}")))?),
    };
    let is_used = valid_plan.is_some_and(|p| p.get("used_at").is_some_and(|v| !v.is_null()));
    let (live, last_used) = if !is_used { (parsed.clone(), None) } else { (None, parsed.clone()) };
    let presets: Vec<Value> = REBOOT_PRESETS.iter().map(|(id, label, doc)| json!({"id": id, "label": label, "doc": doc})).collect();
    let agents = reboot_agents(store);
    let fills = reboot_fills(store, &agents);
    let zone = store.owner_zone();
    Ok(json!({
        "state": "ok", "next": reboot_record_line(valid_plan, &zone), "plan": live, "saved": live.is_some(),
        "last_used": last_used, "seats": agents, "presets": presets, "fills": fills, "default_preset": "as-is", "notes": [],
    }))
}

pub(crate) fn read_skill(store: &DecisionStore, raw_path: &str) -> Result<Value, (u16, String)> {
    let wanted = raw_path.trim();
    if wanted.is_empty() { return Err((404, "say which skill: its path as this page lists it".into())); }
    let homes: Vec<PathBuf> = vec![
        store.state_root().join("skills"),
        store.global_dir().join("skills"),
        store.global_dir().join("skills-hub"),
    ];
    let (mut skills, mut seen_homes) = (Vec::new(), HashSet::new());
    for home in homes {
        let Ok(real_home) = fs::canonicalize(&home) else { continue };
        if !real_home.is_dir() || !seen_homes.insert(real_home) { continue; }
        let Ok(entries) = fs::read_dir(&home) else { continue };
        let mut child_paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        child_paths.sort();
        for p in child_paths {
            let entry = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if entry.starts_with('.') || !p.is_dir() { continue; }
            let disabled = entry.ends_with(".disabled");
            let name = entry.strip_suffix(".disabled").unwrap_or(entry);
            let (has_manifest, hash) = match read_regular(&p.join("SKILL.md"), store.max_bytes()) {
                Ok(Some(bytes)) => (true, Value::String(hex_encode(&sha256(&[&bytes]))[..12].to_owned())),
                _ => (false, Value::Null),
            };
            let is_link = fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink());
            let real = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            let release = is_link && real.to_string_lossy().contains("/culture/") && real.to_string_lossy().contains(&format!("/skills/{entry}"));
            let mut row = Map::new();
            for (k, v) in [
                ("name", json!(name)), ("disabled", json!(disabled)), ("home", json!(home.display().to_string())),
                ("path", json!(p.display().to_string())), ("real", json!(real.display().to_string())),
                ("hash", hash), ("has_manifest", json!(has_manifest)), ("release", json!(release)),
            ] { row.insert(k.into(), v); }
            skills.push(row);
        }
    }
    let (mut by_real, mut by_hash): (BTreeMap<_, HashSet<_>>, BTreeMap<_, HashSet<_>>) = (BTreeMap::new(), BTreeMap::new());
    for r in &skills {
        let n = r["name"].as_str().unwrap_or("").to_owned();
        by_real.entry(n.clone()).or_default().insert(r["real"].as_str().unwrap_or("").to_owned());
        by_hash.entry(n).or_default().insert(r["hash"].as_str().map(str::to_owned));
    }
    let wanted_path = Path::new(wanted);
    for mut r in skills {
        let (sh, dv) = {
            let n = r["name"].as_str().unwrap_or("");
            (by_real.get(n).is_some_and(|s| s.len() > 1), by_hash.get(n).is_some_and(|s| s.len() > 1))
        };
        r.insert("shadowed".into(), json!(sh));
        r.insert("diverged".into(), json!(dv));
        if Path::new(r["path"].as_str().unwrap_or("")) == wanted_path { return Ok(Value::Object(r)); }
    }
    Err((404, format!("not a skill this page lists: {wanted}")))
}

fn parse_frontmatter(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") { return map; }
    for line in lines {
        if line.trim() == "---" { break; }
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_owned(), v.trim().trim_matches('"').trim_matches('\'').to_owned());
        }
    }
    map
}

fn read_store_review(store: &DecisionStore) -> Value {
    let store_dir = store.global_dir().join("store");
    let (mut entries, mut candidate, mut provisional) = (Vec::new(), 0u64, 0u64);
    if store_dir.exists() {
        for sub in STORE_SUBDIRS {
            let dir = store_dir.join(sub);
            if !dir.exists() { continue; }
            let Ok(read) = fs::read_dir(&dir) else { return json!({"unavailable": true, "why": format!("store dir {} unreadable", dir.display())}) };
            let mut files: Vec<PathBuf> = read.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
            files.sort();
            for f in files {
                let bytes = match read_regular(&f, store.max_bytes()) { Ok(Some(b)) => b, Ok(None) => continue, Err(why) => return json!({"unavailable": true, "why": why}) };
                let Ok(text) = String::from_utf8(bytes) else { return json!({"unavailable": true, "why": format!("{} invalid UTF-8", f.display())}) };
                let fm = parse_frontmatter(&text);
                let g = |k: &str| fm.get(k).map(String::as_str).unwrap_or("");
                let status = g("status");
                if status != "candidate" && status != "provisional" { continue; }
                if status == "candidate" { candidate += 1; } else { provisional += 1; }
                let sr = g("statement");
                let statement = if sr.chars().count() > REVIEW_STMT_CAP { format!("{}...", sr.chars().take(REVIEW_STMT_CAP).collect::<String>()) } else { sr.to_owned() };
                let conf = fm.get("confidence").and_then(|s| s.parse::<f64>().ok()).map_or(Value::Null, |c| json!(c));
                let fid = f.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                entries.push(json!({
                    "id": fm.get("id").map(String::as_str).filter(|s| !s.is_empty()).unwrap_or(fid),
                    "type": fm.get("type").map(String::as_str).unwrap_or(sub.trim_end_matches('s')),
                    "status": status, "statement": statement, "source": g("source"),
                    "captured_ts": fm.get("stated_ts").or_else(|| fm.get("updated_ts")).map(String::as_str).unwrap_or(""),
                    "scope": fm.get("scope").map(String::as_str).unwrap_or("global"),
                    "confidence": conf, "xrev_by": g("xrev_by"), "xrev_ts": g("xrev_ts"),
                }));
            }
        }
    }
    json!({"entries": entries, "counts": {"candidate": candidate, "provisional": provisional}})
}

fn read_task_notes(store: &DecisionStore, raw_id: &str) -> Result<Value, (u16, String)> {
    let rid = raw_id.trim();
    if rid.is_empty() { return Err((400, "id is required".into())); }
    let row = &match show_task(store, rid) {
        Ok(Some(row)) => row,
        Ok(None) => return Err((404, format!("{rid} does not exist"))),
        Err(why) => return Ok(json!({"unavailable": true, "why": why})),
    };
    let tid = row.get("id").and_then(Value::as_str).unwrap_or(rid);
    let comments: Vec<Value> = row.get("comments").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).map(|c| {
        let ts = c.get("ts").and_then(Value::as_str).unwrap_or("");
        // The native record stamps a comment with `at`, the routed ledgers with `ts`.
        let ts_epoch = c.get("ts_epoch").or_else(|| c.get("at")).and_then(Value::as_f64).map(|at| at as i64).or_else(|| UtcTimestamp::parse_iso_utc(ts).map(|t| t.unix_parts().0));
        let by = c.get("by").and_then(Value::as_str).filter(|s| !s.is_empty());
        let author = c.get("author").and_then(Value::as_str).filter(|s| !s.is_empty()).or(by).unwrap_or("legacy");
        let mut item = json!({"ts": ts, "ts_epoch": ts_epoch, "by": by, "author": author, "text": c.get("text").and_then(Value::as_str).unwrap_or("")});
        if c.get("unreadable").and_then(Value::as_bool) == Some(true) { item["unreadable"] = Value::Bool(true); }
        item
    }).collect();
    let meld = if let Some(num) = tid.strip_prefix("task/").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        let project = row.get("project").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("fleet");
        let room = format!("{project}-{num}");
        let checked = read_checked(&ChatStore::new(store.chat_dir(), store.state_root()).with_settings_root(store.global_dir()), &room);
        let total = checked.rows.len();
        let lines: Vec<Value> = checked.rows[total.saturating_sub(20)..].iter().map(|r| {
            json!({"id": r.get("id").cloned().unwrap_or(Value::Null), "ts": r.get("ts").cloned().unwrap_or(Value::Null),
                   "from": r.get("from").cloned().unwrap_or(Value::Null), "text": r.get("text").cloned().unwrap_or(Value::Null)})
        }).collect();
        json!({"room": room, "total": total, "lines": lines})
    } else { Value::Null };
    Ok(json!({"id": tid, "title": s_of(row, "title"), "comments": comments, "note": s_of(row, "note"), "meld": meld}))
}

/// Each switch as it stands: his override, else the catalog's own default. The Switches page and the door's form read it.
pub(crate) fn toggle_rows<'s>(settings: &Map<String, Value>, product: Option<&Product>, specs: impl IntoIterator<Item = &'s ToggleSpec>) -> Map<String, Value> {
    let ga = match settings.get("actuators.enabled") { None => Ok(true), Some(Value::Bool(b)) => Ok(*b), Some(_) => Err(()) };
    specs.into_iter().map(|spec| {
        let cat_default = if settings.contains_key(spec.key) { None } else { product.and_then(|p| p.lookup(spec.key, None)).map(|(v, _)| val::to_serde(&v)) };
        (spec.name.to_owned(), eval_toggle(spec, settings, ga, cat_default))
    }).collect()
}

fn eval_toggle(spec: &ToggleSpec, settings: &Map<String, Value>, ga: Result<bool, ()>, cat_default: Option<Value>) -> Value {
    // No override saved: the catalog entry's own default is the switch's state; the compiled-in
    // value is only the fallback when the catalog cannot be read.
    let raw = settings.get(spec.key).cloned().or(cat_default).unwrap_or_else(|| spec.default_str.map_or(Value::Bool(spec.default_bool), |s| json!(s)));
    let enabled = if let Some(on_str) = spec.on_str { raw.as_str().map(|s| s == on_str).ok_or(()) }
    else { raw.as_bool().ok_or(()).and_then(|b| if spec.name.starts_with("actuators.") { ga.map(|g| b && g) } else { Ok(b) }) };
    match enabled {
        Ok(en) => json!({"key": spec.key, "value": raw, "enabled": en, "status": "observed", "producer": spec.producers}),
        Err(()) => json!({"key": spec.key, "value": Value::Null, "enabled": Value::Null, "status": "UNKNOWN"}),
    }
}

pub(crate) fn read_toggle(store: &DecisionStore, name: &str) -> Result<Value, (u16, String)> {
    let requested: Vec<&ToggleSpec> = if name.is_empty() { TOGGLES.iter().collect() }
    else if let Some(spec) = TOGGLES.iter().find(|t| t.name == name) { vec![spec] }
    else { return Err((404, format!("{name} is not an optional control"))); };
    let toggles = match read_settings_map(store) {
        Err(_) => requested.iter().map(|spec| (spec.name.to_owned(), json!({"key": spec.key, "value": Value::Null, "enabled": Value::Null, "status": "UNKNOWN"}))).collect(),
        Ok(settings) => toggle_rows(&settings, crate::owner_writes::settings_product(store).ok().as_ref(), requested),
    };
    Ok(json!({ "toggles": toggles }))
}

#[cfg(test)]
mod delta_tests {
    use super::*;

    #[test]
    fn read_settings_map_resolves_words_deltas_for_rungs_and_caps() {
        let root = std::env::temp_dir().join(format!("owner-reads-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({
                "judge.rungs": {"add": [], "drop": ["public-push"]},
                "subagent_cap.by_family": {"add": ["demo=4"], "drop": ["none"]},
            }).to_string(),
        ).unwrap();
        let store = DecisionStore::new(global.clone(), root.join("chat"), root.clone());
        let cap = read_capacity(&store, "demo").expect("read_capacity");
        assert_eq!(cap["limit"], json!(4), "delta subagent_cap.by_family must resolve: {cap}");
        let rungs = read_settings_map(&store).expect("settings")["judge.rungs"].as_array().cloned().expect("a list");
        assert!(!rungs.contains(&json!("public-push")) && !rungs.is_empty(), "delta judge.rungs must resolve: {rungs:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reboot_record_line_prints_in_clock_zone_not_computer_zone() {
        // Guard: skip if zoneinfo is not installed (CI images, Alpine).
        if !std::path::Path::new("/usr/share/zoneinfo/Asia/Tokyo").exists() {
            fleetd_infra::not_run_here!("zoneinfo missing: /usr/share/zoneinfo/Asia/Tokyo");
            return;
        }
        let root = std::env::temp_dir().join(format!("owner-reads-zone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        // Set clock.zone to Tokyo (UTC+9), which differs from the computer's zone (typically UTC or local).
        std::fs::write(
            global.join("settings.json"),
            json!({"clock.zone": "Asia/Tokyo"}).to_string(),
        ).unwrap();
        let store = DecisionStore::new(global.clone(), root.join("chat"), root.clone());
        let plan = json!({
            "v": 1,
            "preset": "as-is",
            "saved_at": 1705320000.0,
            "by": "test",
            "seats": {"agent-a": "resume"},
            "others": "resume"
        });
        std::fs::write(global.join("reboot-plan.json"), plan.to_string()).unwrap();
        let result = read_reboot_plan(&store).expect("read_reboot_plan");
        let next = result["next"].as_str().expect("next is a string");
        // In Tokyo (UTC+9), 12:00 UTC = 21:00 JST, so the line must say "9:00 PM".
        // In UTC or most Western zones, it would say "12:00 PM" or similar.
        assert!(next.contains("9:00 PM"), "the saved time must print in clock.zone (Tokyo), not the computer's: {next}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
