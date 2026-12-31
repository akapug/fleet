//! Batch 1 (first 16) `POST /api/owner/*` Owner Door write handlers.
//!
//! Every file read uses `owner_reads::read_regular` (`open_no_follow` + byte bound) and every
//! state update writes atomically via `fleetd_infra::fs::replace_atomic` under `LockGuard`.

use crate::registry::post;
use crate::decisions::DecisionStore;
use crate::owner_writes_b2::{ask_seat_verb, said_refused};
use crate::owner_reads::{
    burn_family_names, cap_day_end, cap_day_moment, config_backups_dir, find_codex_member, format_utc_min,
    has_parent_dir, inspect_home_auth, estate_config_roots, load_accounts_doc, load_accounts_state,
    now_epoch, read_config_backups, read_friction_dial, read_json_opt, read_regular,
    sorted_json_paths, valid_word_token,
    ACCOUNT_FIELDS, DIAL_KEY, DIAL_MAX, DIAL_MIN,
};
use fleetd_store::estate_config;
use crate::settings::DEFAULT_MOOD_STICKERS;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256};
use fleetd_infra::fs::{configwrite, open_no_follow, replace_atomic, LockGuard, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::{RevertOpts, SetOpts, WriteResult};
use fleetd_store::settings::scoped::BY_FAMILY;
use fleetd_store::settings::{models, val, SettingsDuty};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) type WriteRes = Result<Value, (u16, Value)>;

const ACCOUNT_NEW: [&str; 6] = ["vendor", "plan", "count", "good_for", "not_for", "reach"];
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(20);

pub(crate) fn handle_post(store: &DecisionStore, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
    let res = match path {
        post::ACCOUNTS => post_accounts(store, payload),
        post::ACTUATORS => post_actuators(store, payload),
        post::BURN_DECLARE => post_burn_declare(store, payload),
        post::CAPACITY_SET => post_capacity_set(store, payload),
        post::CODEX_RESET => post_codex_reset(store, payload),
        post::CONFIG => post_config(store, payload),
        post::CONFIG_RESTORE => post_config_restore(store, payload),
        post::CWD => post_cwd(store, payload),
        post::EXPERTS => post_experts(store, payload),
        post::FORCE_MOVE => post_force_move(store, payload),
        post::FRICTION_DIAL => post_friction_dial(store, payload),
        post::FURLOUGH_RECALL => post_furlough_recall(store, payload),
        post::HOMES => post_homes(store, payload),
        post::KUDOS => post_kudos(store, payload),
        post::LAUNCH => post_launch(store, payload),
        post::MODELS => post_models(store, payload),
        _ => return None,
    };
    Some(match res { Ok(v) => (200, v), Err(e) => e })
}

pub(crate) fn e400(m: impl Into<String>) -> (u16, Value) { (400, json!({"error": m.into()})) }
pub(crate) fn e409(m: impl Into<String>, code: &str) -> (u16, Value) { (409, json!({"error": m.into(), "code": code})) }
pub(crate) fn e503(m: impl Into<String>) -> (u16, Value) { (503, json!({"error": m.into()})) }
pub(crate) fn now_iso() -> String { UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_else(|| "1970-01-01T00:00:00Z".into()) }
fn rand_hex6() -> String { random_bytes::<6>().map(|b| hex_encode(&b)).unwrap_or_else(|_| "000000000000".into()) }
pub(crate) fn trim_s(v: Option<&Value>) -> &str { v.and_then(Value::as_str).map(str::trim).unwrap_or("") }
pub(crate) fn plain_text(v: Option<&Value>, cap: usize) -> Option<String> {
    let s = v.and_then(Value::as_str)?.split_whitespace().collect::<Vec<_>>().join(" ");
    (!s.is_empty() && !s.starts_with('-') && s.len() <= cap).then_some(s)
}
fn check_keys(payload: &Map<String, Value>, allowed: &[&str]) -> Result<(), (u16, Value)> {
    let stray: Vec<&str> = payload.keys().map(String::as_str).filter(|k| !allowed.contains(k)).collect();
    if stray.is_empty() { Ok(()) } else { Err(e400(format!("not a field here: {}", stray.join(", ")))) }
}
pub(crate) fn lock_path_wait(path: &Path, wait: Duration) -> Result<LockGuard, String> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?; }
    LockGuard::exclusive_until(path, Instant::now() + wait, LOCK_POLL).map_err(|e| format!("lock busy: {e}"))
}
pub(crate) fn lock_path_raw(path: &Path) -> Result<LockGuard, String> {
    lock_path_wait(path, LOCK_WAIT)
}
pub(crate) fn lock_for(path: &Path) -> Result<LockGuard, (u16, Value)> {
    lock_path_raw(&PathBuf::from(format!("{}.lock", path.display()))).map_err(e503)
}
fn lock_for_wait(path: &Path, wait: Duration) -> Result<LockGuard, (u16, Value)> {
    lock_path_wait(&PathBuf::from(format!("{}.lock", path.display())), wait).map_err(e503)
}
// writes: fleet's own
pub(crate) fn write_atomic_raw(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?; }
    replace_atomic(path, bytes, ReplaceOptions { mode }).map_err(|e| match e {
        ReplaceError::NotPublished(ioe) | ReplaceError::PublishedButNotSynced(ioe) => format!("write {}: {ioe}", path.display()),
    })
}
// writes: fleet's own
pub(crate) fn write_atomic_bytes(path: &Path, bytes: &[u8], mode: u32) -> Result<(), (u16, Value)> {
    write_atomic_raw(path, bytes, mode).map_err(e503)
}
// writes: fleet's own
pub(crate) fn write_json_raw(path: &Path, val: &Value, mode: u32) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(val).map_err(|e| format!("encode JSON: {e}"))?;
    bytes.push(b'\n');
    write_atomic_raw(path, &bytes, mode)
}
pub(crate) fn write_json_atomic(path: &Path, val: &Value) -> Result<(), (u16, Value)> {
    write_json_raw(path, val, 0o600).map_err(e503)
}
// writes: fleet's own
pub(crate) fn append_jsonl_raw(path: &Path, row: &Value) -> Result<(), String> {
    let _g = lock_path_raw(&PathBuf::from(format!("{}.lock", path.display())))?;
    let mut line = serde_json::to_vec(row).map_err(|e| format!("encode JSONL: {e}"))?;
    line.push(b'\n');
    let mut f = open_no_follow(path, OpenOptions::new().create(true).append(true), false).map_err(|e| format!("open {}: {e}", path.display()))?;
    if !f.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    f.write_all(&line).and_then(|()| f.flush()).map_err(|e| format!("write {}: {e}", path.display()))
}
pub(crate) fn append_jsonl(path: &Path, row: &Value) -> Result<(), (u16, Value)> {
    append_jsonl_raw(path, row).map_err(e503)
}
pub(crate) fn read_json_obj_or_empty(path: &Path, max_bytes: usize, malformed: &str) -> Result<Map<String, Value>, (u16, Value)> {
    match read_json_opt(path, max_bytes).map_err(e503)? {
        Some((Value::Object(m), _)) => Ok(m),
        None => Ok(Map::new()),
        Some(_) => Err(e503(malformed)),
    }
}
// writes: fleet's own
fn edit_json_obj<F>(store: &DecisionStore, path: &Path, f: F) -> WriteRes
where
    F: FnOnce(&mut Map<String, Value>) -> WriteRes,
{
    let _g = lock_for(path)?;
    let mut map = read_json_obj_or_empty(path, store.max_bytes(), &format!("{} is not a JSON object", path.display()))?;
    let out = f(&mut map)?;
    write_json_atomic(path, &Value::Object(map))?;
    Ok(out)
}
/// The fleet settings product `fleet settings set` writes: its file, lock, catalog and settings-changes.jsonl.
pub(crate) fn settings_product(store: &DecisionStore) -> Result<Product, (u16, Value)> {
    SettingsDuty::new_at(store.global_dir(), store.state_root()).fold().get("fleet").cloned().ok_or_else(|| e503("this door has no settings bound"))
}
pub(crate) fn owner_admit(product: &Product) -> impl Fn(&str) -> Result<(), String> + '_ {
    move |key: &str| match product.cat.authority_of(key).and_then(|a| a.get("write")).and_then(val::Value::as_str) {
        None | Some("identity.add" | "settings.set") => Ok(()),
        // The guard kinds a turn he opened passes, what a guest's turn may do, the machines agents administer, cross-repo task grant scope, whose members count as members, whether a project's people answer its cards, which project's home shows this Fleet to him, which project's home may keep a private copy of his own talk with agents, whose members may sign in here, and console visitors are set by his own page alone (Guards).
        Some(_) if matches!(key, crate::guards_page::TURN_KEY | crate::guards_page::GUEST_KEY | crate::guards_page::HOSTS_KEY | crate::guards_page::GRANT_SCOPE_KEY | crate::guards_page::MEMBERS_KEY | fleetd_chat::owner_cards::PEOPLE_ANSWER | fleetd_line::LOOK_KEY | fleetd_line::OWN_TALK_KEY | crate::linked::KEY | crate::people::KEY) => Ok(()),
        Some("seats.manage") if product.cat.entry(key).is_some_and(|e| e.get("choice").is_some()) => Ok(()),
        Some(grant) => Err(format!("{key} needs the {grant} grant: set it with `fleet settings set`")),
    }
}
/// One press as the one settings writer's write, as him: the value the key holds now, and the writer's line when that is
/// what it held.
pub(crate) fn set_setting(store: &DecisionStore, product: &Product, key: &str, value: &Value, opts: &SetOpts<'_>) -> Result<(Value, Option<String>), (u16, Value)> {
    write_answer(product.set_key(key, val::from_serde(value), store.owner_name(), opts, &owner_admit(product)), value)
}
/// One press that takes this layer's own value of a key out, a trial's with what it replaced: the key reads what is beneath.
pub(crate) fn take_back(store: &DecisionStore, product: &Product, key: &str, project: Option<&str>, because: &str, version: i64) -> Result<(), (u16, Value)> {
    let opts = RevertOpts { project, because, expected_version: Some(version), drop_dose: true, to_default: true, ..RevertOpts::default() };
    write_answer(product.revert_keys(Some(&[key.to_owned()]), false, store.owner_name(), &opts, &owner_admit(product)), &Value::Null).map(|_| ())
}
fn write_answer(result: WriteResult, value: &Value) -> Result<(Value, Option<String>), (u16, Value)> {
    match result {
        WriteResult::Wrote { new_value, .. } => Ok((val::to_serde(&new_value), None)),
        WriteResult::Unchanged(line) => Ok((value.clone(), Some(line))),
        WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => Err(verb_refused(why)),
        WriteResult::UnknownKey(key) => Err(verb_refused(format!("{key} is not a settings key of this release"))),
        WriteResult::VersionConflict => Err(e409("the settings changed while this press was read; nothing was set", "stale")),
    }
}
pub(crate) fn verb_refused(why: String) -> (u16, Value) { (400, json!({"error": why, "code": "refused"})) }
fn valid_account_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}
fn valid_model_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'@' | b'+' | b'-'))
}
fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

fn post_accounts(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    const ACCOUNTS_LOCK_WAIT_S: f64 = 30.0;
    post_accounts_with_wait(store, payload, fleetd_infra::time::safe_duration_secs(ACCOUNTS_LOCK_WAIT_S))
}

// writes: fleet's own
fn post_accounts_with_wait(store: &DecisionStore, payload: &Map<String, Value>, wait: Duration) -> WriteRes {
    let (action, id, rev) = (trim_s(payload.get("action")), trim_s(payload.get("id")), trim_s(payload.get("revision")));
    if !matches!(action, "save" | "remove") || !valid_account_id(id) {
        return Err(e400("action is save or remove, and id is the account's id (lowercase letters, digits, . _ -)"));
    }
    if rev.is_empty() { return Err(e409("the form's revision is required; reload it. Nothing was saved.", "conflict")); }
    let path = store.global_dir().join("accounts.json");
    let _g = lock_for_wait(&path, wait)?;
    let (mut rows, cur_rev, is_map) = load_accounts_doc(store).map_err(e503)?;
    if cur_rev != rev {
        return Err(e409("it changed since this form opened; reload it and make the change again. Nothing was saved.", "conflict"));
    }
    let done = if action == "remove" {
        if rows.remove(id).is_none() {
            return Err(e409("it changed since this form opened (the row is gone); reload it. Nothing was saved.", "conflict"));
        }
        format!("Removed {id}.")
    } else {
        let fields = payload.get("fields").and_then(Value::as_object).filter(|m| !m.is_empty()).ok_or_else(|| e400("nothing changed"))?;
        let known: HashSet<&str> = ACCOUNT_FIELDS.iter().map(|(k, _)| *k).collect();
        let mut patch = Map::new();
        for (k, v) in fields {
            if !known.contains(k.as_str()) || v.is_boolean() { return Err(e400(format!("{k} is not a valid account field"))); }
            let cleaned = match v {
                Value::String(s) => {
                    let t = s.trim();
                    if t.len() > 2000 || t.contains('\n') || t.starts_with('-') { return Err(e400(format!("{k} must be one line"))); }
                    if k == "plan_policy" && !t.is_empty() {
                        serde_json::from_str::<Value>(t).map_err(|_| e400("plan_policy is one line of JSON"))?
                    } else { Value::String(t.to_owned()) }
                }
                Value::Number(_) => v.clone(),
                Value::Object(_) | Value::Array(_) if k == "plan_policy" => v.clone(),
                _ => return Err(e400(format!("{k} is not a valid account field"))),
            };
            if k == "plan_policy" && !cleaned.is_null() && cleaned != Value::String(String::new()) {
                validate_plan_policy(&cleaned)?;
            }
            patch.insert(k.clone(), cleaned);
        }
        if !rows.contains_key(id) {
            let missing: Vec<&str> = ACCOUNT_NEW.iter().copied().filter(|k| match patch.get(*k) {
                None | Some(Value::Null) => true,
                Some(Value::String(s)) => s.trim().is_empty(),
                _ => false,
            }).collect();
            if !missing.is_empty() { return Err(e400(format!("a new account needs {}", missing.join(", ")))); }
        }
        let mut merged = rows.get(id).and_then(Value::as_object).cloned().unwrap_or_default();
        merged.insert("id".into(), json!(id));
        merged.extend(patch);
        rows.insert(id.to_owned(), Value::Object(merged));
        format!("Saved {id}.")
    };
    if is_map {
        // Only the row this write touched changes: it goes back by short name with no `id` (the key is it), and every
        // other row and `version` stay as they were. The revision is the file's own digest.
        let (mut doc, _) = read_json_opt(&path, store.max_bytes()).map_err(e503)?.ok_or_else(|| e503("the accounts list vanished under its lock"))?;
        let held = doc.get_mut("accounts").and_then(Value::as_object_mut).ok_or_else(|| e503("the accounts list is no map"))?;
        let taken_off = !rows.contains_key(id);
        match rows.remove(id) {
            Some(Value::Object(mut row)) => { row.remove("id"); held.insert(id.to_owned(), Value::Object(row)); }
            _ => { held.remove(id); }
        }
        // A name taken off is kept as taken off, so that no seeding brings it back.
        if let Some(gone) = doc.get_mut("removed").and_then(Value::as_array_mut) {
            gone.retain(|name| name.as_str() != Some(id));
            if taken_off { gone.push(json!(id)); }
        } else if taken_off {
            doc["removed"] = json!([id]);
        }
        write_json_atomic(&path, &doc)?;
        let (_, new_rev) = load_accounts_state(store).map_err(e503)?;
        return Ok(json!({"ok": true, "said": done, "revision": new_rev}));
    }
    let list: Vec<Value> = rows.into_values().collect();
    let new_rev = hex_encode(&sha256(&[&serde_json::to_vec(&list).unwrap_or_default()]))[..16].to_owned();
    write_json_atomic(&path, &json!({"revision": new_rev, "accounts": list}))?;
    Ok(json!({"ok": true, "said": done, "revision": new_rev}))
}

fn post_actuators(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let because = plain_text(payload.get("because"), 2000).ok_or_else(|| e400("say why: a rate without a reason is unreadable"))?;
    let rate = payload.get("rate").and_then(Value::as_i64).filter(|r| (0..=100).contains(r))
        .ok_or_else(|| e400("a sampling rate is a whole percent, 0 to 100"))?;
    set_setting(store, &settings_product(store)?, "actuators.sampling.rate_pct", &json!(rate), &SetOpts { because: &because, ..SetOpts::default() })?;
    Ok(json!({"ok": true, "said": format!("Sampling rate is now {rate}%."), "rate_pct": rate}))
}

fn post_burn_declare(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (family, colour, until_w, reason) = (
        trim_s(payload.get("family")), trim_s(payload.get("colour")).to_ascii_uppercase(),
        trim_s(payload.get("until")), trim_s(payload.get("reason")),
    );
    if !burn_family_names(store).map_err(e503)?.contains(family) { return Err(e400(format!("{family:?} is not a family fleet reads"))); }
    if !matches!(colour.as_str(), "YELLOW" | "ORANGE" | "RED") { return Err(e400("a declaration is YELLOW, ORANGE or RED")); }
    let dur_s = match until_w { "24h" => 86_400, "7d" => 7 * 86_400, _ => return Err(e400("until is 24h or 7d")) };
    if reason.is_empty() { return Err(e400("say why: a declaration without a reason is unreadable")); }
    let now = now_epoch();
    let until_s = now + dur_s;
    let path = store.global_dir().join(".state/burn-declarations.json");
    let zone = store.owner_zone();
    edit_json_obj(store, &path, |doc| {
        let fams = doc.entry("families").or_insert_with(|| json!({}));
        if !fams.is_object() { *fams = json!({}); }
        fams.as_object_mut().unwrap().insert(family.to_owned(), json!({"colour": colour, "until": until_s, "declared_at": now, "why": reason, "lighten": true}));
        Ok(json!({"ok": true, "said": format!("Declared {family} {colour} until {}.", format_utc_min(until_s, &zone))}))
    })
}

fn post_capacity_set(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (name, because) = (trim_s(payload.get("name")), trim_s(payload.get("because")));
    if !valid_word_token(name) { return Err(e400("name must be one exact seat or family token")); }
    if because.is_empty() { return Err(e400("say why: a cap without a reason is unreadable")); }
    let cap_n = match payload.get("n") {
        Some(Value::String(s)) if s.trim() == "default" => None,
        Some(Value::Number(num)) if num.as_i64().is_some_and(|v| v >= -1) => num.as_i64(),
        _ => return Err(e400("n must be an integer -1 or more, or default")),
    };
    let opt_str = |k: &str, msg: &str| match payload.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())),
        _ => Err(e400(msg)),
    };
    let (until, premise) = (opt_str("until", "until is a YYYY-MM-DD calendar day")?, opt_str("premise", "premise is one canonical store id")?);
    if cap_n.is_none() && (until.is_some() || premise.is_some()) { return Err(e400("expiry and premise are only for a count")); }
    if let Some(d) = until {
        if !(d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-' && UtcTimestamp::parse_iso_utc(d).is_some()) {
            return Err(e400(format!("--until {d:?} is no YYYY-MM-DD calendar day")));
        }
        // A limit holds to the end of its day on his clock (`cap_day_end`, the moment `read_cap_word` lifts it at):
        // one already over would be saved as "set" and do nothing.
        if cap_day_end(store, d).is_some_and(|end| end <= now_epoch()) {
            return Err(e400("That day is past. Pick today or a later day."));
        }
    }
    if let Some(pr) = premise { if !valid_word_token(pr) { return Err(e400(format!("--premise {pr:?} is no canonical store id"))); } }
    // The other words ride through; the version refuses a write another settings write came before, and the form's own
    // version one that his page did not show.
    let product = settings_product(store)?;
    let version = product.version().map_err(e503)?;
    if crate::owner_reads::read_capacity(store, name).map_err(|(_, why)| e503(why))?["version"].as_str() != payload.get("expected").and_then(Value::as_str) {
        return Err(e409("It changed since this page was read; nothing was changed.", "stale"));
    }
    let held = product.lookup(BY_FAMILY, None).map(|(v, _)| val::to_serde(&v)).unwrap_or_default();
    let (old, mut words): (Vec<String>, Vec<String>) = held.as_array().into_iter().flatten().filter_map(Value::as_str)
        .filter(|w| w.contains('=')).map(str::to_owned).partition(|w| w.split_once('=').is_some_and(|(h, _)| h == name));
    let said = match cap_n {
        Some(n) => {
            let mut w = format!("{name}={n}");
            if let Some(d) = until { w.push_str(&format!(":valid_until={d}")); }
            if let Some(p) = premise { w.push_str(&format!(":premise={p}")); }
            words.push(w);
            let ends = until.map_or_else(String::new, |d| cap_day_moment(store, d).map_or_else(String::new, |moment| format!(", until {moment}")));
            match n {
                -1 => format!("No limit is set for {name} now{ends}."),
                1 => format!("{name}'s limit is now 1 helper at once{ends}."),
                _ => format!("{name}'s limit is now {n} helpers at once{ends}."),
            }
        }
        // Nothing stood and nothing is written: the press says so, never that a word was removed.
        None if old.is_empty() => format!("{name} had no limit of its own; nothing changed."),
        None => format!("{name}'s own limit is taken out."),
    };
    if cap_n.is_some() || !old.is_empty() {
        let opts = SetOpts {
            because, expected_version: Some(version), drop_name: cap_n.is_none().then_some(name), ends_elsewhere: until.is_some(), ..SetOpts::default()
        };
        set_setting(store, &product, BY_FAMILY, &json!(words), &opts)?;
    }
    let replaced: Vec<String> = old.iter().map(|w| format!("replacing {w}")).collect();
    Ok(json!({"ok": true, "said": said, "replaced": replaced, "words": words}))
}

fn post_codex_reset(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let key = trim_s(payload.get("member"));
    if find_codex_member(store, key).map_err(e503)?.is_none() {
        return Err(e400("this pooled Codex member is not available for an owner reset"));
    }
    Err(e409(
        "Nothing was used: fleet cannot use a reset yet. Open Orca and press Redeem for this account.",
        "refused",
    ))
}

/// Where a save through the door lands, and the family it writes as.
///
/// A file the door has never shown him is not saved over: the gate can name one that is not there
/// yet (which `fleet configs edit` needs to create a new file), and a save here would create it.
fn classify_editable_config(store: &DecisionStore, raw_path: &str) -> Result<(PathBuf, &'static str), (u16, Value)> {
    let got = estate_config(&estate_config_roots(store)[..], raw_path.trim())
        .map_err(|why| (400, json!({"error": format!("Not saved: {why}")})))?;
    if !got.read.exists {
        return Err(e400(format!("Not saved: {} does not exist", got.path.display())));
    }
    if let Some(why) = got.readonly {
        return Err(e400(format!("Not saved: {why}")));
    }
    Ok((got.path, got.kind))
}

/// A configwrite refusal as the door's answer: the retryable conflict keeps its `conflict` code,
/// a payload the writer refuses is a 400, and a write that may have landed is an UNKNOWN 503 —
/// `fleet configs edit`'s own rule (configs_cli `format_cw_err`).
fn config_write_refusal(err: &configwrite::CwError) -> (u16, Value) {
    if err.published {
        return e503(format!("Outcome UNKNOWN: {}", err.message));
    }
    match err.code {
        "conflict" => e409(format!("Not saved: {}", err.message), "conflict"),
        "validation" | "newline" | "too-large" | "not-regular" | "encoding" => {
            e400(format!("Not saved: {}", err.message))
        }
        _ => e503(format!("Not saved: {}", err.message)),
    }
}

// writes: the config file the owner's form names; asked fleetd owner door
fn save_config_locked(store: &DecisionStore, path: &Path, kind: &str, new_bytes: &[u8], revision: &str, done: String) -> WriteRes {
    let new_str = std::str::from_utf8(new_bytes).map_err(|_| e400("Not saved: content is not valid UTF-8"))?;
    match configwrite::write(path, new_str, revision, kind, &config_backups_dir(store)) {
        Ok(wrote) => Ok(json!({"ok": true, "said": done, "revision": wrote.revision})),
        Err(err) => Err(config_write_refusal(&err)),
    }
}

fn post_config(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    if content.is_empty() { return Err(e400("path and non-empty content are required")); }
    let rev = trim_s(payload.get("revision"));
    if rev.is_empty() { return Err(e409("the editor's revision is required; reload it. Nothing was saved.", "conflict")); }
    let (path, kind) = classify_editable_config(store, trim_s(payload.get("path")))?;
    let done = format!("Saved {}.", path.display());
    save_config_locked(store, &path, kind, content.as_bytes(), rev, done)
}

fn post_config_restore(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let backup = trim_s(payload.get("backup"));
    if backup.is_empty() || backup.len() > 4096 || backup.contains('\n') || !backup.starts_with('/') || has_parent_dir(Path::new(backup)) {
        return Err(e400("say which backup of which file"));
    }
    let rev = trim_s(payload.get("revision"));
    if rev.is_empty() { return Err(e409("the editor's revision is required; reload it. Nothing was put back.", "conflict")); }
    let (path, kind) = classify_editable_config(store, trim_s(payload.get("path")))?;
    let path_str = path.display().to_string();
    if !read_config_backups(store, &path_str, &path).iter().any(|b| b.get("backup").and_then(Value::as_str) == Some(backup)) {
        return Err(e400("not a backup of that file"));
    }
    let bbytes = read_regular(Path::new(backup), store.max_bytes()).map_err(e503)?.ok_or_else(|| e400("backup file no longer exists"))?;
    // A backup holds the file's raw bytes; the writer's contract is the decoded text — a UTF-8
    // BOM comes off the way configwrite::read takes it, or encode would write it twice.
    let bbytes = bbytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bbytes.as_slice());
    save_config_locked(store, &path, kind, bbytes, rev, format!("Put back the backup over {path_str}; what was there is backed up."))
}

fn post_cwd(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    check_keys(payload, &["sid", "cwd"])?;
    let sid = trim_s(payload.get("sid"));
    if sid.is_empty() || sid.len() > 400 || sid.contains('\n') { return Err(e400("sid is required")); }
    let cwd_val = match payload.get("cwd") {
        Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.starts_with('/') && !s.contains('\n') && s.len() <= 4096 && !has_parent_dir(Path::new(s)) => json!(s),
        _ => return Err(e400("cwd must be an absolute path or null")),
    };
    edit_json_obj(store, &store.global_dir().join("session-cwd.json"), |map| {
        let said = if cwd_val.is_null() { map.remove(sid); format!("Cleared re-home for {sid}.") }
        else { map.insert(sid.to_owned(), cwd_val.clone()); format!("Re-homed {sid}.") };
        Ok(json!({"ok": true, "sid": sid, "cwd": cwd_val, "said": said}))
    })
}

fn post_experts(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    use fleetd_seats::experts;
    let action = trim_s(payload.get("action"));
    if !matches!(action, "ask" | "expire" | "expire-idle") {
        return Err(e400("action is one of ask, expire, expire-idle"));
    }
    // One topic: a comma would ask, and pay for, several.
    let topic = (action != "expire-idle").then(|| trim_s(payload.get("topic")));
    if topic.is_some_and(|t| t.is_empty() || t.len() > 200 || t.starts_with('-') || t.contains(',') || t.bytes().any(|b| b < 0x20)) {
        return Err(e400("topic is an expert's topic: one line with no comma, never starting with -"));
    }
    if let ("ask", Some(topic)) = (action, topic) {
        // `fleet expert ask`, run as him: it forks the expert's session and answers the ask's id at once.
        let q = plain_text(payload.get("question"), 4000).ok_or_else(|| e400("question is required, at most 4000 chars, never starting with -"))?;
        let (rc, said) = ask_seat_verb(store, &["expert", "ask", topic, q.as_str(), "--json"], "Not asked")?;
        let id = first_json(&said).filter(|_| rc == 0).and_then(|v| v["ask_id"].as_str().map(str::to_owned));
        let Some(id) = id else { return Err(said_refused(store, &["expert", "ask", topic], ("Not asked", true), &said)) };
        return Ok(json!({"ok": true, "action": action, "topic": topic, "ask_id": id, "at": format!("/experts?ask={}", crate::pages_b2::qenc(&id)),
            "said": format!("Asked the {topic} expert. Its answer stands at the top of this page once it is ready.")}));
    }
    // The one pass over the registry this page reads, as the clock and `fleet expert expire [--topic]` run it.
    let bg_host = crate::owner_reads::read_settings_map(store).map_err(e503)?.get("experts.claude_bg_host").and_then(Value::as_bool) == Some(true);
    let expiry = experts::Expiry { idle_s: experts::IDLE_EXPIRE_S, lock_wait_s: experts::LOCK_WAIT_S, bg_host };
    let found = experts::expire_idle(store.global_dir(), expiry, true, topic, now_epoch() as f64).map_err(|e| e503(e.to_string()))?;
    let expired: Vec<&str> = found.iter().filter(|e| e["archived"] == true).filter_map(|e| e["topic"].as_str()).collect();
    let kept = found.len() - found.iter().filter(|e| e["archived"] == true).count();
    if let Some(topic) = topic {
        if let Some(why) = found.iter().find_map(|e| e["cleanup_error"].as_str()) {
            return Err(said_refused(store, &["expert", "expire", "--topic", topic], ("Not archived", true), why));
        }
        if expired.is_empty() { return Err(e409(format!("Not done: there is no warm expert of {topic}."), "conflict")); }
        return Ok(json!({"ok": true, "action": action, "expired": expired, "said": format!("Archived the {topic} expert.")}));
    }
    let said = match (expired.len(), kept) {
        (0, 0) => "None was idle long enough to archive.".to_owned(),
        (n, 0) => format!("Archived {n} idle expert{}.", if n == 1 { "" } else { "s" }),
        (n, k) => format!("Archived {n}; {k} could not be stopped and stayed."),
    };
    Ok(json!({"ok": true, "action": action, "expired": expired, "said": said}))
}

/// The JSON a verb printed first; its notes may follow it.
fn first_json(said: &str) -> Option<Value> { serde_json::Deserializer::from_str(said).into_iter().next()?.ok() }

/// The Experts page at `?ask=ID`: what `fleet expert ask --status ID` reads, above the library.
pub(crate) fn expert_answer(store: &DecisionStore, id: &str) -> String {
    let shown = |words: &str| crate::seat_refusal::plain(words, true).0;
    let (topic, words) = match ask_seat_verb(store, &["expert", "ask", "--status", id, "--json"], "Not read") {
        Ok((rc, said)) => match first_json(&said).filter(|_| rc == 0) {
            Some(rec) => (rec["topic"].as_str().map(str::to_owned), match rec["status"].as_str() {
                Some("done") => rec["answer"].as_str().unwrap_or("").to_owned(),
                Some("running") => "The expert is still at work. Load this page again in a minute.".to_owned(),
                _ => format!("No answer: {}", shown(rec["error"].as_str().unwrap_or("the ask ended without one"))),
            }),
            None => (None, format!("Not read: {}", shown(&said))),
        },
        Err((_, body)) => (None, body["error"].as_str().unwrap_or("Not read.").to_owned()),
    };
    let of = topic.map(|t| format!(" of the {t} expert")).unwrap_or_default();
    format!(r#"<div class="press"><h3>The answer{}</h3><output>{}</output></div>"#, crate::render::esc(&of), crate::render::esc(&words))
}

fn post_force_move(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (row, to) = (trim_s(payload.get("row")), trim_s(payload.get("to")));
    let reason = plain_text(payload.get("reason"), 2000).ok_or_else(|| e400("row, to (a seat) and reason are required"))?;
    if row.is_empty() || !valid_word_token(to) { return Err(e400("row, to (a seat) and reason are required")); }
    let expected = payload.get("expected").cloned().unwrap_or(Value::Null);
    if !(expected.is_null() || expected.is_string()) { return Err(e400("expected must be a seat name or null")); }
    let task = task_or_refusal(store, row)?;
    let cur_owner = task.get("owner").cloned().unwrap_or(Value::Null);
    if cur_owner != expected { return Err(e409(format!("{row} moved to {} since the page read it; nothing was forced", cur_owner.as_str().unwrap_or("nobody")), "stale")); }
    let tid = task.get("id").and_then(Value::as_str).unwrap_or(row);
    // His press is the approval a seat's `--apply` gives, so the move is made and not only proposed.
    let args = [tid, "--owner", to, "--force", "--reason", reason.as_str(), "--apply"];
    owner_task_verb(store, "owner.run", json!({"verb": "fleet step", "args": args}))?;
    let from = cur_owner.as_str().unwrap_or("nobody");
    Ok(json!({"ok": true, "row": tid, "from": cur_owner, "to": to, "said": format!("Moved {tid} from {from} to {to}. {from} can no longer write to it; it and the project's lead are told.")}))
}

/// The task a press names, as duty 8 reads it.
pub(crate) fn task_or_refusal(store: &DecisionStore, rid: &str) -> WriteRes {
    crate::owner_reads::show_task(store, rid).map_err(|why| e503(format!("Not done: the task did not read ({why})")))?.ok_or_else(|| e400(format!("Not done: no such task {rid}")))
}

pub(crate) fn owner_task_verb(store: &DecisionStore, op: &str, request: Value) -> Result<(), (u16, Value)> {
    let run = store.owner_tasks().ok_or_else(|| verb_refused("Not done: this door has no task verbs bound".into()))?;
    let request = match request { Value::Object(map) => map, _ => Map::new() };
    let got = run(op, request).map_err(|why| (503, json!({"error": format!("Outcome UNKNOWN: {why}. Read the task again before pressing twice."), "code": "unknown"})))?;
    if got.get("exit").or_else(|| got.get("rc")).and_then(Value::as_i64) == Some(0) { return Ok(()); }
    let words = got.get("stderr").and_then(Value::as_str).or_else(|| got.get("notes").and_then(|n| n.get(0)).and_then(Value::as_str)).unwrap_or("").trim();
    let why = words.lines().next().unwrap_or("").trim_start_matches("fleet step: ").trim_start_matches("fab task comment: ");
    Err(verb_refused(format!("Not done: {}", if why.is_empty() { "duty 8 refused it and gave no reason" } else { why })))
}

fn post_friction_dial(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let value = payload.get("value").and_then(Value::as_i64).ok_or_else(|| e400("the dial is a whole number"))?;
    let expected = payload.get("expected").and_then(Value::as_i64).ok_or_else(|| e400("the dial is a whole number"))?;
    if !(DIAL_MIN..=DIAL_MAX).contains(&value) { return Err(e400(format!("the dial must be from {DIAL_MIN} to {DIAL_MAX}"))); }
    edit_json_obj(store, &store.global_dir().join("registry-authored.json"), |doc| {
        let cur = read_friction_dial(store).get("value").and_then(Value::as_i64).unwrap_or(5);
        if cur != expected { return Err(e409(format!("the dial moved to {cur} since the page showed {expected}; nothing was set"), "stale")); }
        let host = doc.entry("host").or_insert_with(|| json!({}));
        if !host.is_object() { *host = json!({}); }
        host.as_object_mut().unwrap().insert(DIAL_KEY.into(), json!({"value": value, "by": store.owner_name(), "ts": now_epoch()}));
        Ok(json!({"ok": true, "value": value, "said": format!("Friction dial set to {value}.")}))
    })
}

// writes: fleet's own
fn post_furlough_recall(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    check_keys(payload, &["epoch"])?;
    let wanted = match payload.get("epoch") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= 400 && !s.contains('\n') => (!s.trim().is_empty()).then_some(s.trim()),
        _ => return Err(e400("epoch must be a single line")),
    };
    let (now, mut epochs, mut seats) = (now_epoch(), Vec::new(), BTreeSet::new());
    let mdir = store.global_dir().join("drain-manifests");
    if mdir.exists() {
        for p in sorted_json_paths(&mdir, true).map_err(e503)? {
            let _g = lock_for(&p)?;
            let Some((Value::Object(mut m), _)) = read_json_opt(&p, store.max_bytes()).map_err(e503)? else { continue };
            if m.get("kind").and_then(Value::as_str) != Some("furlough") || m.get("woken_at").is_some_and(|v| !v.is_null()) { continue; }
            let ep = m.get("epoch").and_then(Value::as_str).unwrap_or("").to_owned();
            if wanted.is_some_and(|w| w != ep) { continue; }
            for mem in m.get("members").and_then(Value::as_array).into_iter().flatten() {
                if let Some(s) = mem.get("seat").and_then(Value::as_str) { seats.insert(s.to_owned()); }
            }
            m.insert("woken_at".into(), json!(now));
            if let Some(arr) = m.entry("recalls").or_insert_with(|| json!([])).as_array_mut() { arr.push(json!({"at": now, "by": store.owner_name()})); }
            write_json_atomic(&p, &Value::Object(m))?;
            epochs.push(ep);
        }
    }
    if wanted.is_some() && epochs.is_empty() { return Err(e400(format!("no live furlough epoch {}", wanted.unwrap_or("")))); }
    let (global, mut recalled) = (store.global_dir(), Vec::new());
    crate::seat_rest::import_legacy(store, now as f64).map_err(e503)?;
    for rec in crate::seat_rest::live_furloughs(global, now as f64).map_err(e503)? {
        if wanted.is_none() || seats.contains(&rec.seat) {
            let why = Some("furlough recalled from the owner door");
            if fleetd_seats::wake::rest::end(global, &rec.seat, store.owner_name(), "owner", why, now as f64).map_err(e503)?.is_some() {
                recalled.push(rec.seat);
            }
        }
    }
    recalled.sort();
    Ok(json!({"ok": true, "epochs": epochs, "recalled": recalled, "said": "Recalled."}))
}

// writes: fleet's own
fn post_homes(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    check_keys(payload, &["action", "provider", "email", "name"])?;
    let (action, provider) = (trim_s(payload.get("action")), trim_s(payload.get("provider")));
    if !matches!(provider, "claude" | "codex") { return Err(e400("provider must be claude or codex")); }
    let root = store.state_root().join(format!("{provider}-homes"));
    if action == "create" {
        let src = { let n = trim_s(payload.get("name")); if !n.is_empty() { n } else { trim_s(payload.get("email")) } };
        let mut slug = String::new();
        for ch in src.to_ascii_lowercase().chars() {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') { slug.push(ch); }
            else if ch == '@' { slug.push_str("-at-"); } else if !slug.ends_with('-') { slug.push('-'); }
        }
        let slug: String = slug.trim_matches(|c| c == '.' || c == '-').chars().take(64).collect();
        if slug.is_empty() || !valid_word_token(&slug) { return Err(e400("email or valid name is required")); }
        let dir = root.join(&slug);
        if dir.exists() { return Err(e409(format!("home {slug} already exists"), "conflict")); }
        fs::create_dir_all(&dir).map_err(|e| e503(format!("mkdir {}: {e}", dir.display())))?;
        return Ok(json!({"ok": true, "name": slug, "provider": provider, "path": dir.display().to_string(), "said": format!("Prepared {provider} home {slug}.")}));
    }
    let name = trim_s(payload.get("name"));
    if !valid_word_token(name) || name.starts_with('.') { return Err(e400("name is required")); }
    let (live, arch) = (root.join(name), root.join(".archive").join(name));
    match action {
        "verify" | "migrate" => {
            if !is_real_dir(&live) { return Err(e400(format!("no {provider} home named {name}"))); }
            let (authed, identity) = inspect_home_auth(&live, provider, store.max_bytes());
            Ok(json!({"ok": true, "name": name, "provider": provider, "authed": authed, "identity": identity, "canonical": true, "said": format!("{action} {name}: done.")}))
        }
        "archive" => {
            if !is_real_dir(&live) { return Err(e400(format!("no {provider} home named {name}"))); }
            if arch.exists() { return Err(e409(format!("{name} is already archived"), "conflict")); }
            fs::create_dir_all(root.join(".archive")).and_then(|()| fs::rename(&live, &arch)).map_err(|e| e503(format!("archive {name}: {e}")))?;
            Ok(json!({"ok": true, "name": name, "provider": provider, "archived": true, "said": format!("Archived {name}.")}))
        }
        "unarchive" => {
            if !is_real_dir(&arch) { return Err(e400(format!("no archived {provider} home named {name}"))); }
            if live.exists() { return Err(e409(format!("{name} already exists"), "conflict")); }
            fs::rename(&arch, &live).map_err(|e| e503(format!("unarchive {name}: {e}")))?;
            Ok(json!({"ok": true, "name": name, "provider": provider, "archived": false, "said": format!("Restored {name}.")}))
        }
        _ => Err(e400("action must be create, verify, archive, unarchive or migrate")),
    }
}

fn post_kudos(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let seat = trim_s(payload.get("seat"));
    if !valid_word_token(seat) { return Err(e400("seat is a seat name")); }
    let word = trim_s(payload.get("sticker")).to_ascii_lowercase();
    if word.is_empty() || !DEFAULT_MOOD_STICKERS.iter().any(|c| *c == word) {
        return Err(e400(format!("{word:?} is not a sticker: the catalog holds {}", DEFAULT_MOOD_STICKERS.join(", "))));
    }
    let id = rand_hex6();
    let mut row = json!({"v": 1, "kind": "kudos", "seat": seat, "from": store.owner_name(), "sticker": word, "ts": now_iso(), "id": id});
    for key in ["for", "why"] {
        if let Some(val) = payload.get(key).filter(|v| !v.is_null()) {
            let s = val.as_str().ok_or_else(|| e400(format!("--{key} must be a printable line")))?;
            let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
            if !clean.is_empty() {
                if clean.len() > 200 || s.chars().any(char::is_control) { return Err(e400(format!("--{key} must be <= 200 printable chars"))); }
                row[key] = json!(clean);
            }
        }
    }
    append_jsonl(&store.state_root().join("seat-mood.jsonl"), &row)?;
    Ok(json!({"ok": true, "id": id, "seat": seat, "sticker": word, "said": format!("Gave {seat} a {word}.")}))
}

fn post_launch(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let sid = trim_s(payload.get("session"));
    let b = sid.as_bytes();
    if !((4..=64).contains(&b.len()) && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))) {
        return Err(e400("session is a session id"));
    }
    let short = &sid[..sid.len().min(8)];
    crate::owner_writes_b2::run_seat_verb(store, &["sessions", "resume", sid, "--go"], "Not opened")?;
    Ok(json!({"ok": true, "session": sid, "said": format!("Opened session {short} in a pane.")}))
}

fn post_models(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let action = trim_s(payload.get("action"));
    // A press left empty says what to write, in the words of the page's own forms.
    let missing = match action {
        "set" if ["name", "role"].iter().any(|k| trim_s(payload.get(*k)).is_empty()) => Some("Name the model and pick its role."),
        "tree-set" if payload.get("tree").is_none() || trim_s(payload.get("because")).is_empty() => Some("Write who is asked, in order, with commas between them, and say why."),
        "tree-add" | "tree-rm" if ["word", "because"].iter().any(|k| trim_s(payload.get(*k)).is_empty()) => Some("Write who is asked and say why."),
        _ => None,
    };
    if let Some(say) = missing { return Err(e400(say)); }
    let because = plain_text(payload.get("because"), 2000).ok_or_else(|| e400(match action {
        "set" => "Say why: the ledger keeps it.",
        "drop" => "Say why it is disqualified: the ledger keeps it.",
        "trial" => "Say why it comes back: the ledger keeps it.",
        _ => "because is required",
    }))?;
    // A rung is free text on purpose (a seat or a family, `fleet models`), so only its shape is checked.
    let shape = "letters, digits and . _ / @ + - only, no spaces, starting with a letter or digit";
    let word = |k: &str| match trim_s(payload.get(k)) {
        "" => Err(e400(format!("{} is required", if k == "word" { "a rung" } else { k }))),
        w if valid_model_name(w) => Ok(w.to_owned()),
        w if k == "word" => Err(e400(format!("\"{w}\" cannot be a rung. A rung is one seat, one family, council or wait-for-reset: {shape}."))),
        w => Err(e400(format!("\"{w}\" cannot be a {k}: {shape}."))),
    };
    let count = |k: &str, least: u64| payload.get(k).and_then(Value::as_u64).filter(|n| *n >= least).map(|n| n.to_string()).ok_or_else(|| e400(format!("{k} must be {least} or more")));
    let mut argv = match action {
        "set" => vec!["set".to_owned(), word("name")?, word("role")?],
        "promote" | "demote" | "drop" | "trial" | "unrank" => vec![action.to_owned(), word("name")?],
        "rank" => vec!["rank".to_owned(), word("name")?, count("rank", 1)?],
        "approve" | "reject" => vec![action.to_owned(), count("index", 0)?],
        "tree-set" => {
            let rungs = payload.get("tree").and_then(Value::as_array).ok_or_else(|| e400("tree list is required"))?;
            let rungs = rungs.iter().map(|v| Some(trim_s(Some(v)).to_owned()).filter(|w| valid_model_name(w))).collect::<Option<Vec<_>>>();
            [vec!["tree".to_owned(), "set".to_owned()], rungs.ok_or_else(|| e400(format!("Each rung is one word, with commas between them: {shape}.")))?].concat()
        }
        "tree-add" => {
            let at = payload.get("at").filter(|v| !v.is_null()).map(|_| count("at", 1)).transpose()?;
            ["tree".to_owned(), "add".to_owned(), word("word")?].into_iter().chain(at).collect()
        }
        "tree-rm" => vec!["tree".to_owned(), "rm".to_owned(), word("word")?],
        _ => return Err(e400("unknown models action")),
    };
    argv.extend(["--because".to_owned(), because]);
    let product = settings_product(store)?;
    // The list closes up when one is answered: the place alone would answer whatever moved into it.
    if matches!(action, "approve" | "reject") {
        let at = payload.get("index").and_then(Value::as_u64).and_then(|i| usize::try_from(i).ok());
        let row = at.and_then(|i| models::Reader { product: &product }.proposals().ok()?.into_iter().nth(i));
        let same = |row: &val::Value| [("name", "model"), ("role", "role"), ("at", "at")].iter().all(|(sent, held)| trim_s(payload.get(*sent)) == row.get(held).and_then(val::Value::as_str).unwrap_or("").trim());
        if trim_s(payload.get("name")).is_empty() || !row.is_some_and(|row| same(&row)) { return Err(e409("This proposal was already answered. Nothing was changed.", "stale")); }
    }
    let (out, err, rc) = models::serve_words(&argv, &product, Some(store.owner_name()), &owner_admit(&product));
    // An approval is two writes: the second can be refused after the first stood.
    if rc != 0 && action == "approve" && !out.is_empty() { return Err(e503(format!("the approval did not complete and its role may already have changed; read Models before pressing again. {}", err.join(" ")))); }
    // The command's own name in front of its reason says nothing to him.
    if rc != 0 {
        let why = err.join(" ");
        return Err(verb_refused(why.split_once("REFUSED; nothing written: ").map_or_else(|| why.clone(), |(_, why)| format!("Not saved: {why}."))));
    }
    // The verb's last line is what stands now; `unrank` ends on the writer's own.
    let last = out.last().map_or("Saved", |l| l.trim());
    let said = match action {
        "unrank" => format!("Unranked {}.", argv[1]),
        // A number past the end of the ranking lands at its end; say that, or #1 looks like a mistake.
        "rank" if !last.starts_with(&format!("#{} ", argv[2])) => format!("{last}. You asked for #{}, past the end of your ranking, so it is last.", argv[2]),
        _ => format!("{last}."),
    };
    let mut answer = json!({"ok": true, "action": action, "said": said});
    // Answered: the page is read again without the form, not with the next proposal in it.
    if matches!(action, "approve" | "reject") { answer["at"] = json!("/models"); }
    Ok(answer)
}

const PLAN_POLICY_MAX_PERIODS: usize = 32;
const PLAN_POLICY_MAX_SEATS: i64 = 999;
const PLAN_POLICY_MAX_WEIGHT: f64 = 1_000_000.0;
const PLAN_POLICY_TEXT_CHARS: usize = 300;

fn validate_plan_policy(policy: &Value) -> Result<(), (u16, Value)> {
    let check_obj = |obj: &Map<String, Value>| -> Result<(), (u16, Value)> {
        for key in ["seats", "concurrency_seats"] {
            if let Some(n) = obj.get(key).and_then(Value::as_i64) {
                if !(1..=PLAN_POLICY_MAX_SEATS).contains(&n) {
                    return Err(e400(format!("plan_policy {key}={n} exceeds max seats ({PLAN_POLICY_MAX_SEATS})")));
                }
            }
        }
        for key in ["weight", "capacity_weight", "planning_weight"] {
            if let Some(w) = obj.get(key).and_then(Value::as_f64) {
                if !w.is_finite() || !(0.0..=PLAN_POLICY_MAX_WEIGHT).contains(&w) {
                    return Err(e400(format!("plan_policy {key}={w} exceeds max weight ({PLAN_POLICY_MAX_WEIGHT})")));
                }
            }
        }
        for key in ["plan_class", "class", "quote", "owner_quote", "citation"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                if s.chars().count() > PLAN_POLICY_TEXT_CHARS {
                    return Err(e400(format!("plan_policy {key} length exceeds max text chars ({PLAN_POLICY_TEXT_CHARS})")));
                }
            }
        }
        Ok(())
    };

    if let Some(obj) = policy.as_object() {
        check_obj(obj)?;
        if let Some(periods) = obj.get("periods").and_then(Value::as_array) {
            if periods.len() > PLAN_POLICY_MAX_PERIODS {
                return Err(e400(format!("plan_policy has {} periods, exceeding max periods ({PLAN_POLICY_MAX_PERIODS})", periods.len())));
            }
            for item in periods {
                if let Some(pobj) = item.as_object() {
                    check_obj(pobj)?;
                }
            }
        }
    } else if let Some(arr) = policy.as_array() {
        if arr.len() > PLAN_POLICY_MAX_PERIODS {
            return Err(e400(format!("plan_policy has {} periods, exceeding max periods ({PLAN_POLICY_MAX_PERIODS})", arr.len())));
        }
        for item in arr {
            if let Some(pobj) = item.as_object() {
                check_obj(pobj)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod account_settings_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tmp_store(tag: &str) -> (PathBuf, DecisionStore) {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("g5-ow-acct-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        fs::create_dir_all(&global).unwrap();
        let store = DecisionStore::new(global.clone(), dir.join("chat"), global);
        (dir, store)
    }

    #[test]
    fn post_accounts_honours_lock_wait_s_and_plan_policy_bounds() {
        let (dir, store) = tmp_store("bounds");

        let (_, rev) = load_accounts_state(&store).unwrap();
        let make_payload = |pp: Value| {
            let mut m = Map::new();
            m.insert("action".into(), json!("save"));
            m.insert("id".into(), json!("acct-1"));
            m.insert("revision".into(), json!(rev));
            m.insert("fields".into(), json!({
                "vendor": "claude", "plan": "max", "count": 1,
                "good_for": "code", "not_for": "none", "reach": "all",
                "plan_policy": pp
            }));
            m
        };

        // Exceeds max periods
        let too_many_periods = vec![json!({}); PLAN_POLICY_MAX_PERIODS + 1];
        let err = post_accounts(&store, &make_payload(json!({"periods": too_many_periods}))).unwrap_err();
        assert_eq!(err.0, 400);
        assert!(err.1["error"].as_str().unwrap().contains("max periods"));

        // Exceeds max seats
        let err = post_accounts(&store, &make_payload(json!({"seats": PLAN_POLICY_MAX_SEATS + 1}))).unwrap_err();
        assert_eq!(err.0, 400);
        assert!(err.1["error"].as_str().unwrap().contains("max seats"));

        // Exceeds max weight
        let err = post_accounts(&store, &make_payload(json!({"weight": PLAN_POLICY_MAX_WEIGHT + 1.0}))).unwrap_err();
        assert_eq!(err.0, 400);
        assert!(err.1["error"].as_str().unwrap().contains("max weight"));

        // Exceeds text chars
        let err = post_accounts(&store, &make_payload(json!({"citation": "x".repeat(PLAN_POLICY_TEXT_CHARS + 1)}))).unwrap_err();
        assert_eq!(err.0, 400);
        assert!(err.1["error"].as_str().unwrap().contains("max text chars"));

        // Within all bounds succeeds
        let ok = post_accounts(&store, &make_payload(json!({"periods": [{"seats": PLAN_POLICY_MAX_SEATS, "weight": PLAN_POLICY_MAX_WEIGHT, "citation": "x".repeat(PLAN_POLICY_TEXT_CHARS)}]}))).unwrap();
        assert_eq!(ok["ok"], json!(true));

        // Lock wait respects timeout (0.1s -> refuses 503 under held lock)
        let lock_file = PathBuf::from(format!("{}.lock", store.global_dir().join("accounts.json").display()));
        let _held = LockGuard::exclusive_until(&lock_file, Instant::now() + Duration::from_secs(1), LOCK_POLL).unwrap();
        let (_, rev2) = load_accounts_state(&store).unwrap();
        let mut p2 = make_payload(json!({"seats": 2}));
        p2.insert("revision".into(), json!(rev2));
        let busy = post_accounts_with_wait(&store, &p2, Duration::from_millis(100)).unwrap_err();
        assert_eq!(busy.0, 503);

        let _ = fs::remove_dir_all(&dir);
    }

    /// The inventory is stored as a MAP by short name (28 members live): the owner form read only a list and answered 503 on it.
    #[test]
    fn accounts_form_reads_and_saves_the_map_the_inventory_is_stored_as() {
        let (dir, store) = tmp_store("map");
        let path = store.global_dir().join("accounts.json");
        let mut rows = Map::new();
        for n in 0..28 {
            rows.insert(format!("acct-{n}"), json!({"vendor": "openai", "plan": "pro", "good_for": "code", "not_for": "none", "reach": "all", "count": 1}));
        }
        fs::write(&path, json!({"version": 1, "accounts": rows, "removed": {}}).to_string()).unwrap();

        let (held, rev) = load_accounts_state(&store).unwrap();
        assert_eq!(held.len(), 28);
        let mut payload = Map::new();
        payload.insert("action".into(), json!("save"));
        payload.insert("id".into(), json!("acct-3"));
        payload.insert("revision".into(), json!(rev));
        payload.insert("fields".into(), json!({"notes": "kept"}));
        post_accounts(&store, &payload).unwrap();

        let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let map = after["accounts"].as_object().expect("still a map by short name");
        assert_eq!((map.len(), after["version"].clone(), map["acct-3"]["notes"].clone()), (28, json!(1), json!("kept")));
        assert!(map["acct-3"].get("id").is_none(), "the key is the id");
        assert_eq!(load_accounts_state(&store).unwrap().0.len(), 28);
        let _ = fs::remove_dir_all(&dir);
    }
}
