//! Batch 1 (first 17) `POST /api/owner/*` Owner Door write handlers.
//!
//! Every file read uses `owner_reads::read_regular` (`open_no_follow` + byte bound) and every
//! state update writes atomically via `fleetd_infra::fs::replace_atomic` under `LockGuard`.

use crate::decisions::DecisionStore;
use crate::owner_reads::{
    burn_family_names, find_codex_member, format_utc_min, has_mixed_newlines,
    has_parent_dir, inspect_home_auth, is_project_modules_json, load_accounts_state,
    now_epoch, read_config_backups, read_friction_dial, read_json_opt, read_regular,
    read_settings_map, resolve_estate_config_path, sorted_json_paths, valid_word_token,
    ACCOUNT_FIELDS, DIAL_KEY, DIAL_MAX, DIAL_MIN,
};
use crate::settings::DEFAULT_MOOD_STICKERS;
use fleetd_infra::crypto::{hex_encode, random_bytes, sha256};
use fleetd_infra::fs::{open_no_follow, replace_atomic, LockGuard, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) type WriteRes = Result<Value, (u16, Value)>;

const ACCOUNT_NEW: [&str; 6] = ["vendor", "plan", "count", "good_for", "not_for", "reach"];
const DEFAULT_MODEL_ROLES: [&str; 4] = ["primary", "secondary", "trial", "dropped"];
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(20);

pub(crate) fn handle_post(store: &DecisionStore, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
    let res = match path {
        "/api/owner/accounts" => post_accounts(store, payload),
        "/api/owner/actuators" => post_actuators(store, payload),
        "/api/owner/burn/declare" => post_burn_declare(store, payload),
        "/api/owner/capacity/set" => post_capacity_set(store, payload),
        "/api/owner/codex-reset" => post_codex_reset(store, payload),
        "/api/owner/config" => post_config(store, payload),
        "/api/owner/config/restore" => post_config_restore(store, payload),
        "/api/owner/cwd" => post_cwd(store, payload),
        "/api/owner/experts" => post_experts(store, payload),
        "/api/owner/force-move" => post_force_move(store, payload),
        "/api/owner/friction/dial" => post_friction_dial(store, payload),
        "/api/owner/furlough/recall" => post_furlough_recall(store, payload),
        "/api/owner/homes" => post_homes(store, payload),
        "/api/owner/inject/act" => post_inject_act(store, payload),
        "/api/owner/kudos" => post_kudos(store, payload),
        "/api/owner/launch" => post_launch(store, payload),
        "/api/owner/models" => post_models(store, payload),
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
pub(crate) fn lock_path_raw(path: &Path) -> Result<LockGuard, String> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?; }
    LockGuard::exclusive_until(path, Instant::now() + LOCK_WAIT, LOCK_POLL).map_err(|e| format!("lock busy: {e}"))
}
pub(crate) fn lock_for(path: &Path) -> Result<LockGuard, (u16, Value)> {
    lock_path_raw(&PathBuf::from(format!("{}.lock", path.display()))).map_err(e503)
}
pub(crate) fn write_atomic_raw(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| format!("mkdir {}: {e}", p.display()))?; }
    replace_atomic(path, bytes, ReplaceOptions { mode }).map_err(|e| match e {
        ReplaceError::NotPublished(ioe) | ReplaceError::PublishedButNotSynced(ioe) => format!("write {}: {ioe}", path.display()),
    })
}
pub(crate) fn write_atomic_bytes(path: &Path, bytes: &[u8], mode: u32) -> Result<(), (u16, Value)> {
    write_atomic_raw(path, bytes, mode).map_err(e503)
}
pub(crate) fn write_json_raw(path: &Path, val: &Value, mode: u32) -> Result<(), String> {
    let mut bytes = serde_json::to_vec_pretty(val).map_err(|e| format!("encode JSON: {e}"))?;
    bytes.push(b'\n');
    write_atomic_raw(path, &bytes, mode)
}
pub(crate) fn write_json_atomic(path: &Path, val: &Value) -> Result<(), (u16, Value)> {
    write_json_raw(path, val, 0o600).map_err(e503)
}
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
fn task_in_arr<'a>(arr: &'a mut [Value], rid: &str, alt: &str) -> Option<&'a mut Map<String, Value>> {
    arr.iter_mut().filter_map(Value::as_object_mut)
        .find(|t| matches!(t.get("id").and_then(Value::as_str), Some(id) if id == rid || id == alt))
}
fn task_in_map<'a>(m: &'a mut Map<String, Value>, rid: &str, alt: &str) -> Option<&'a mut Map<String, Value>> {
    let k = if m.contains_key(rid) { rid } else { alt };
    m.get_mut(k).and_then(Value::as_object_mut)
}
pub(crate) fn find_task_mut<'a>(doc: &'a mut Value, rid: &str, alt: &str) -> Result<Option<&'a mut Map<String, Value>>, (u16, Value)> {
    Ok(match doc {
        Value::Object(m) => {
            if m.contains_key("tasks") {
                match m.get_mut("tasks") {
                    Some(Value::Object(tm)) => task_in_map(tm, rid, alt),
                    Some(Value::Array(arr)) => task_in_arr(arr, rid, alt),
                    _ => return Err(e503("task-fold.json tasks field is malformed")),
                }
            } else {
                task_in_map(m, rid, alt)
            }
        }
        Value::Array(arr) => task_in_arr(arr, rid, alt),
        _ => return Err(e503("task-fold.json is not a JSON object or array")),
    })
}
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
fn write_settings_keys(store: &DecisionStore, updates: &[(&str, Value)], because: &str) -> Result<(), (u16, Value)> {
    let path = store.global_dir().join("settings.json");
    edit_json_obj(store, &path, |map| {
        for (k, v) in updates { map.insert((*k).to_owned(), v.clone()); }
        Ok(Value::Null)
    })?;
    let ledger = store.global_dir().join("settings-changes.jsonl");
    for (k, v) in updates {
        append_jsonl(&ledger, &json!({"ts": now_iso(), "key": k, "value": v, "because": because, "by": store.owner_name()}))?;
    }
    Ok(())
}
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
    let (action, id, rev) = (trim_s(payload.get("action")), trim_s(payload.get("id")), trim_s(payload.get("revision")));
    if !matches!(action, "save" | "remove") || !valid_account_id(id) {
        return Err(e400("action is save or remove, and id is the account's id (lowercase letters, digits, . _ -)"));
    }
    if rev.is_empty() { return Err(e409("the form's revision is required; reload it. Nothing was saved.", "conflict")); }
    let path = store.global_dir().join("accounts.json");
    let _g = lock_for(&path)?;
    let (mut rows, cur_rev) = load_accounts_state(store).map_err(e503)?;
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
    let list: Vec<Value> = rows.into_values().collect();
    let new_rev = hex_encode(&sha256(&[&serde_json::to_vec(&list).unwrap_or_default()]))[..16].to_owned();
    write_json_atomic(&path, &json!({"revision": new_rev, "accounts": list}))?;
    Ok(json!({"ok": true, "said": done, "revision": new_rev}))
}

fn post_actuators(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let because = plain_text(payload.get("because"), 2000).ok_or_else(|| e400("say why: a rate without a reason is unreadable"))?;
    let rate = payload.get("rate").and_then(Value::as_i64).filter(|r| (0..=100).contains(r))
        .ok_or_else(|| e400("a sampling rate is a whole percent, 0 to 100"))?;
    write_settings_keys(store, &[("actuators.sampling.rate_pct", json!(rate))], &because)?;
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
    edit_json_obj(store, &path, |doc| {
        let fams = doc.entry("families").or_insert_with(|| json!({}));
        if !fams.is_object() { *fams = json!({}); }
        fams.as_object_mut().unwrap().insert(family.to_owned(), json!({"colour": colour, "until": until_s, "declared_at": now, "why": reason, "lighten": true}));
        Ok(json!({"ok": true, "said": format!("Declared {family} {colour} until {}.", format_utc_min(until_s))}))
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
    }
    if let Some(pr) = premise { if !valid_word_token(pr) { return Err(e400(format!("--premise {pr:?} is no canonical store id"))); } }
    let path = store.global_dir().join("settings.json");
    let (said, replaced, words) = {
        let _g = lock_for(&path)?;
        let mut settings = read_settings_map(store).map_err(e503)?;
        let (mut replaced, mut words) = (Vec::new(), Vec::new());
        for w in settings.get("subagent_cap.by_family").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if w.split_once('=').is_some_and(|(h, _)| h == name) { replaced.push(format!("replacing {w}")); }
            else if w.contains('=') { words.push(w.to_owned()); }
        }
        let new_word = cap_n.map(|n| {
            let mut w = format!("{name}={n}");
            if let Some(d) = until { w.push_str(&format!(":valid_until={d}")); }
            if let Some(p) = premise { w.push_str(&format!(":premise={p}")); }
            words.push(w.clone());
            w
        });
        let val = Value::Array(words.iter().map(|w| Value::String(w.clone())).collect());
        settings.insert("subagent_cap.by_family".into(), val.clone());
        write_json_atomic(&path, &Value::Object(settings))?;
        append_jsonl(&store.global_dir().join("settings-changes.jsonl"), &json!({"ts": now_iso(), "key": "subagent_cap.by_family", "value": val, "because": because, "by": store.owner_name()}))?;
        let said = match new_word { Some(w) => format!("Set {name}'s word: {w}."), None => format!("Removed {name}'s word; the next layer decides.") };
        (said, replaced, words)
    };
    Ok(json!({"ok": true, "said": said, "replaced": replaced, "words": words}))
}

fn post_codex_reset(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    // task/13938 criterion (1) and the owner's rule ("dont reset a cred until it is completely
    // empty ok?"): a press may say "Redeemed" only on the vendor's own "reset" answer. gen5 has no
    // vendor reset caller yet (gen3 codexresetcore.consume is still to be ported), so this refuses,
    // changes no count and writes no attempt row claiming a reset; the owner uses Orca's button.
    let key = trim_s(payload.get("member"));
    if find_codex_member(store, key).map_err(e503)?.is_none() {
        return Err(e400("this pooled Codex member is not available for an owner reset"));
    }
    Err(e409(
        "no vendor reset caller is wired in this build: this page did NOT ask OpenAI, changed no count and redeemed nothing; use Orca's own Redeem button for this account until the reset port lands",
        "refused",
    ))
}

fn classify_editable_config(store: &DecisionStore, raw_path: &str) -> Result<(PathBuf, PathBuf, &'static str), (u16, Value)> {
    let (path, canon, kind) = resolve_estate_config_path(
        store,
        raw_path,
        "Not saved",
        "path (the file's full path) is required",
    )
    .map_err(|(st, msg)| (st, json!({"error": msg})))?;
    if is_project_modules_json(store, &path) || is_project_modules_json(store, &canon) {
        return Err(e400("Not saved: this file is read only here (per-project modules.json)"));
    }
    Ok((path, canon, kind))
}

fn save_config_locked(store: &DecisionStore, display_path: &Path, canon_path: &Path, kind: &str, new_bytes: &[u8], revision: &str, done: String) -> WriteRes {
    let _g = lock_for(&store.global_dir().join("config-backups/.write"))?;
    let cur = read_regular(canon_path, store.max_bytes()).map_err(e503)?
        .ok_or_else(|| e400(format!("Not saved: {} does not exist", display_path.display())))?;
    let cur_str = std::str::from_utf8(&cur).map_err(|_| e400("Not saved: file is not valid UTF-8"))?;
    if has_mixed_newlines(cur_str) { return Err(e400("Not saved: a file with mixed newline styles is read only")); }
    if hex_encode(&sha256(&[&cur])) != revision { return Err(e409("Not saved: the config file changed since the editor opened", "conflict")); }
    let new_str = std::str::from_utf8(new_bytes).map_err(|_| e400("Not saved: content is not valid UTF-8"))?;
    if kind == "json" && serde_json::from_str::<Value>(new_str).is_err() { return Err(e400("Not saved: invalid JSON; nothing was written")); }
    let path_str = display_path.display().to_string();
    let base = store.global_dir().join("config-backups");
    let ts = now_iso().replace(['-', ':'], "").replace('Z', "");
    let name = format!("{ts}-{}___{}", rand_hex6(), &hex_encode(&sha256(&[path_str.as_bytes()]))[..20]);
    write_atomic_bytes(&base.join(&name), &cur, 0o600)?;
    write_json_atomic(&base.join(format!("{name}.orig")), &json!({"orig": path_str, "at": now_iso()}))?;
    write_atomic_bytes(canon_path, new_bytes, 0o600)?;
    Ok(json!({"ok": true, "said": done, "revision": hex_encode(&sha256(&[new_bytes]))}))
}

fn post_config(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    if content.is_empty() { return Err(e400("path and non-empty content are required")); }
    let rev = trim_s(payload.get("revision"));
    if rev.is_empty() { return Err(e409("the editor's revision is required; reload it. Nothing was saved.", "conflict")); }
    let (path, canon, kind) = classify_editable_config(store, trim_s(payload.get("path")))?;
    let done = format!("Saved {}.", path.display());
    save_config_locked(store, &path, &canon, kind, content.as_bytes(), rev, done)
}

fn post_config_restore(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let backup = trim_s(payload.get("backup"));
    if backup.is_empty() || backup.len() > 4096 || backup.contains('\n') || !backup.starts_with('/') || has_parent_dir(Path::new(backup)) {
        return Err(e400("say which backup of which file"));
    }
    let rev = trim_s(payload.get("revision"));
    if rev.is_empty() { return Err(e409("the editor's revision is required; reload it. Nothing was put back.", "conflict")); }
    let (path, canon, kind) = classify_editable_config(store, trim_s(payload.get("path")))?;
    let path_str = path.display().to_string();
    if !read_config_backups(store, &path_str).iter().any(|b| b.get("backup").and_then(Value::as_str) == Some(backup)) {
        return Err(e400("not a backup of that file"));
    }
    let bbytes = read_regular(Path::new(backup), store.max_bytes()).map_err(e503)?.ok_or_else(|| e400("backup file no longer exists"))?;
    save_config_locked(store, &path, &canon, kind, &bbytes, rev, format!("Put back the backup over {path_str}; what was there is backed up."))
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
    let action = trim_s(payload.get("action"));
    if !matches!(action, "ask" | "open" | "expire" | "rebuild" | "expire-idle") {
        return Err(e400("action is one of ask, open, expire, rebuild, expire-idle"));
    }
    let reg_path = store.global_dir().join(".state/experts/registry.json");
    if action == "expire-idle" {
        return edit_json_obj(store, &reg_path, |reg| {
            let (now, ts, mut expired) = (now_epoch(), now_iso(), Vec::new());
            for (topic, row) in reg.iter_mut() {
                let Some(obj) = row.as_object_mut() else { continue };
                let warm = obj.get("state").and_then(Value::as_str) == Some("warm");
                let idle = obj.get("idle").and_then(Value::as_bool) == Some(true)
                    || obj.get("expires_at").and_then(Value::as_i64).is_some_and(|e| e <= now);
                if warm && idle { obj.insert("state".into(), json!("archived")); obj.insert("archived_at".into(), json!(ts)); expired.push(topic.clone()); }
            }
            expired.sort();
            Ok(json!({"ok": true, "action": action, "expired": expired, "said": format!("Expired {} idle expert(s).", expired.len())}))
        });
    }
    let topic = trim_s(payload.get("topic"));
    if topic.is_empty() || topic.len() > 200 || topic.starts_with('-') || topic.bytes().any(|b| b < 0x20) {
        return Err(e400("topic is an expert's topic: one line, never starting with - or a space"));
    }
    if action == "ask" {
        let q = plain_text(payload.get("question"), 4000).ok_or_else(|| e400("question is required, at most 4000 chars, never starting with -"))?;
        let id = rand_hex6();
        write_json_atomic(&store.global_dir().join(format!(".state/experts/asks/{id}.json")),
            &json!({"id": id, "topic": topic, "question": q, "by": store.owner_name(), "created_at": now_iso(), "status": "queued"}))?;
        return Ok(json!({"ok": true, "id": id, "action": "ask", "topic": topic, "said": format!("Queued ask {id} for expert {topic}.")}));
    }
    edit_json_obj(store, &reg_path, |reg| {
        let ts = now_iso();
        if action == "expire" {
            let obj = reg.get_mut(topic).and_then(Value::as_object_mut).ok_or_else(|| e400(format!("no expert named {topic}")))?;
            obj.insert("state".into(), json!("archived"));
            obj.insert("archived_at".into(), json!(ts));
        } else {
            let obj = reg.entry(topic.to_owned()).or_insert_with(|| json!({"topic": topic})).as_object_mut().ok_or_else(|| e503("malformed expert entry"))?;
            obj.insert("state".into(), json!("warm"));
            obj.insert("idle".into(), json!(false));
            obj.insert((if action == "rebuild" { "rebuild_requested_at" } else { "last_opened_at" }).into(), json!(ts));
        }
        Ok(json!({"ok": true, "action": action, "topic": topic, "said": format!("Expert {topic}: {action} accepted.")}))
    })
}

fn post_force_move(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (row, to) = (trim_s(payload.get("row")), trim_s(payload.get("to")));
    let reason = plain_text(payload.get("reason"), 2000).ok_or_else(|| e400("row, to (a seat) and reason are required"))?;
    if row.is_empty() || !valid_word_token(to) { return Err(e400("row, to (a seat) and reason are required")); }
    let expected = payload.get("expected").cloned().unwrap_or(Value::Null);
    if !(expected.is_null() || expected.is_string()) { return Err(e400("expected must be a seat name or null")); }
    let path = store.global_dir().join("task-fold.json");
    let _g = lock_for(&path)?;
    let mut doc = read_json_opt(&path, store.max_bytes()).map_err(e503)?.ok_or_else(|| e400(format!("no such task {row}")))?.0;
    let alt = format!("task/{}", row.trim_start_matches('#'));
    let task = find_task_mut(&mut doc, row, &alt)?.ok_or_else(|| e400(format!("no such task {row}")))?;
    let cur_owner = task.get("owner").cloned().unwrap_or(Value::Null);
    if cur_owner != expected { return Err(e409(format!("{row} moved to {cur_owner} since the page read it; nothing was forced"), "stale")); }
    let tid = task.get("id").and_then(Value::as_str).unwrap_or(row).to_owned();
    task.insert("owner".into(), json!(to));
    task.insert("force_move".into(), json!({"from": cur_owner, "to": to, "reason": reason, "by": store.owner_name(), "ts": now_iso()}));
    write_json_atomic(&path, &doc)?;
    Ok(json!({"ok": true, "row": tid, "from": cur_owner, "to": to, "said": format!("Force-moved {tid} to {to}.")}))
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
    // A recall ends only furlough rests (gen3 fleetdrain wake's `only_role="furlough"`), on the one rest record.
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

fn post_inject_act(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    check_keys(payload, &["action", "id", "reason", "owner", "project", "text", "keywords"])?;
    let (action, id) = (trim_s(payload.get("action")), trim_s(payload.get("id")));
    if !matches!(action, "demote" | "undemote" | "pin" | "retire" | "rescope" | "reword" | "keywords") || id.is_empty() || id.len() > 400 || id.contains('\n') {
        return Err(e400("action and id are required"));
    }
    let (reason, owner, project) = (trim_s(payload.get("reason")), trim_s(payload.get("owner")), trim_s(payload.get("project")));
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let keywords: Option<Vec<String>> = match payload.get("keywords") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.contains('\n') && s.len() <= 400 => Some(s.split(',').map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()).collect()),
        Some(Value::Array(arr)) if arr.len() <= 200 && arr.iter().all(|v| v.as_str().is_some_and(|s| !s.contains('\n') && s.len() <= 400)) => {
            Some(arr.iter().filter_map(Value::as_str).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect())
        }
        _ => return Err(e400("keywords must be a list of lines")),
    };
    if matches!(action, "demote" | "pin" | "retire") && reason.is_empty() { return Err(e400(format!("{action} requires a reason"))); }
    if action == "rescope" && owner.is_empty() { return Err(e400("rescope requires owner")); }
    if action == "reword" && text.trim().is_empty() { return Err(e400("reword requires text")); }
    if action == "keywords" && keywords.as_ref().is_none_or(Vec::is_empty) { return Err(e400("keywords requires at least one keyword")); }
    edit_json_obj(store, &store.global_dir().join(".state/inject-actions.json"), |doc| {
        let obj = doc.entry(id.to_owned()).or_insert_with(|| json!({"id": id, "history": []})).as_object_mut().ok_or_else(|| e503("malformed inject entry"))?;
        match action {
            "demote" => { obj.insert("demoted".into(), json!(true)); }
            "undemote" => { obj.insert("demoted".into(), json!(false)); }
            "pin" => { obj.insert("pinned".into(), json!(true)); }
            "retire" => { obj.insert("retired".into(), json!(true)); }
            "rescope" => { obj.insert("owner".into(), if owner == "-" { Value::Null } else { json!(owner) }); }
            "reword" => { obj.insert("text".into(), json!(text)); }
            "keywords" => { obj.insert("keywords".into(), json!(keywords.unwrap_or_default())); }
            _ => {}
        }
        if !project.is_empty() { obj.insert("project".into(), json!(project)); }
        if !reason.is_empty() { obj.insert("reason".into(), json!(reason)); }
        if let Some(arr) = obj.entry("history").or_insert_with(|| json!([])).as_array_mut() {
            arr.push(json!({"action": action, "ts": now_iso(), "by": store.owner_name(), "reason": reason}));
        }
        Ok(json!({"ok": true, "action": action, "id": id, "said": format!("{action} {id}: done.")}))
    })
}

fn post_kudos(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let seat = trim_s(payload.get("seat"));
    if !valid_word_token(seat) { return Err(e400("seat is a seat name")); }
    let word = trim_s(payload.get("sticker")).to_ascii_lowercase();
    let settings = read_settings_map(store).map_err(e503)?;
    let catalog: Vec<String> = match settings.get("mood.stickers").and_then(Value::as_array) {
        Some(arr) => arr.iter().filter_map(Value::as_str).map(str::to_ascii_lowercase).collect(),
        None => DEFAULT_MOOD_STICKERS.iter().map(|s| (*s).to_owned()).collect(),
    };
    if word.is_empty() || !catalog.iter().any(|c| c == &word) {
        return Err(e400(format!("{word:?} is not a sticker: the catalog holds {}", catalog.join(", "))));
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
    crate::owner_writes_b2::run_seat_verb(store, &["sessions", "resume", sid, "--go"], "Not opened", &format!("`fleet sessions resume {short} --go` refused or failed"))?;
    Ok(json!({"ok": true, "session": sid, "said": format!("Opened session {short} in a pane.")}))
}

fn parse_sjson<T: serde::de::DeserializeOwned>(s: &Map<String, Value>, k: &str, d: T) -> Result<T, (u16, Value)> {
    match s.get(k) {
        None | Some(Value::Null) => Ok(d),
        Some(Value::String(raw)) => serde_json::from_str(raw).map_err(|e| e503(format!("{k} invalid JSON: {e}"))),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| e503(format!("{k} wrong shape: {e}"))),
    }
}

fn post_models(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let action = trim_s(payload.get("action"));
    let because = plain_text(payload.get("because"), 2000).ok_or_else(|| e400("because is required"))?;
    let settings = read_settings_map(store).map_err(e503)?;
    let roles: Vec<String> = match settings.get("models.roles").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => DEFAULT_MODEL_ROLES.iter().map(|s| (*s).to_owned()).collect(),
    };
    let mut assign: Map<String, Value> = parse_sjson(&settings, "models.assign", Map::new())?;
    let mut rank: Vec<String> = parse_sjson(&settings, "models.rank", Vec::new())?;
    let mut proposals: Vec<Value> = parse_sjson(&settings, "models.proposals", Vec::new())?;
    let mut tree: Vec<String> = parse_sjson(&settings, "models.review_tree", Vec::new())?;
    let mut updates: Vec<(&str, Value)> = Vec::new();
    let said = match action {
        "set" => {
            let (name, role) = (trim_s(payload.get("name")), trim_s(payload.get("role")));
            if !valid_model_name(name) || !roles.iter().any(|r| r == role) { return Err(e400(format!("{role:?} is not in models.roles"))); }
            assign.insert(name.to_owned(), json!(role));
            updates.push(("models.assign", Value::Object(assign)));
            format!("{name}: {role}.")
        }
        "promote" | "demote" | "drop" | "trial" => {
            let name = trim_s(payload.get("name"));
            if !valid_model_name(name) { return Err(e400("name is required")); }
            let next = match action {
                "drop" => "dropped".to_owned(),
                "trial" => "trial".to_owned(),
                _ => {
                    let cur = assign.get(name).and_then(Value::as_str).ok_or_else(|| e400(format!("{name} has no role to {action}")))?;
                    let pos = roles.iter().position(|r| r == cur).ok_or_else(|| e400(format!("{cur:?} not in models.roles")))?;
                    if action == "promote" { roles.get(pos.checked_sub(1).ok_or_else(|| e400("already at top rung"))?).unwrap().clone() }
                    else { roles.get(pos + 1).ok_or_else(|| e400("already at bottom rung"))?.clone() }
                }
            };
            if !roles.iter().any(|r| r == &next) { return Err(e400(format!("{next:?} not in models.roles"))); }
            assign.insert(name.to_owned(), json!(next));
            updates.push(("models.assign", Value::Object(assign)));
            format!("{name}: {next}.")
        }
        "rank" | "unrank" => {
            let name = trim_s(payload.get("name"));
            if !valid_model_name(name) { return Err(e400("name is required")); }
            rank.retain(|n| n != name);
            let s = if action == "rank" {
                let pos = payload.get("rank").and_then(Value::as_u64).filter(|&p| p >= 1).ok_or_else(|| e400("rank must be >= 1"))?;
                let idx = ((pos - 1) as usize).min(rank.len());
                rank.insert(idx, name.to_owned());
                format!("#{} {name}.", idx + 1)
            } else { format!("Unranked {name}.") };
            updates.push(("models.rank", json!(rank)));
            s
        }
        "approve" | "reject" => {
            let idx = payload.get("index").and_then(Value::as_u64).map(|n| n as usize).ok_or_else(|| e400("index is required"))?;
            if idx >= proposals.len() { return Err(e400(format!("proposal {idx} does not exist"))); }
            let row = proposals.remove(idx);
            let s = if action == "approve" {
                let (m, r) = (row.get("model").and_then(Value::as_str).unwrap_or(""), row.get("role").and_then(Value::as_str).unwrap_or(""));
                if !valid_model_name(m) || !roles.iter().any(|x| x == r) { return Err(e400("proposal names an invalid model or role")); }
                assign.insert(m.to_owned(), json!(r));
                updates.push(("models.assign", Value::Object(assign)));
                format!("Approved proposal {idx}: {m} -> {r}.")
            } else { format!("Rejected proposal {idx}.") };
            updates.push(("models.proposals", json!(proposals)));
            s
        }
        "tree-set" | "tree-add" | "tree-rm" => {
            if action == "tree-set" {
                let arr = payload.get("tree").and_then(Value::as_array).ok_or_else(|| e400("tree list is required"))?;
                tree = arr.iter().map(|v| v.as_str().map(|s| s.trim().to_owned())).collect::<Option<Vec<_>>>().ok_or_else(|| e400("tree entries must be strings"))?;
            } else {
                let w = trim_s(payload.get("word"));
                if w.is_empty() { return Err(e400("word is required")); }
                if action == "tree-add" {
                    if tree.iter().any(|x| x == w) { return Err(e400(format!("rung {w:?} is already in the tree"))); }
                    let idx = match payload.get("at") {
                        None | Some(Value::Null) => tree.len(),
                        Some(v) => v.as_u64().filter(|&p| p >= 1 && (p as usize) <= tree.len() + 1).map(|p| (p - 1) as usize).ok_or_else(|| e400("at must be >= 1"))?,
                    };
                    tree.insert(idx, w.to_owned());
                } else {
                    let before = tree.len();
                    tree.retain(|x| x != w);
                    if tree.len() == before { return Err(e400(format!("rung {w:?} is not in the tree"))); }
                }
            }
            if tree.is_empty() { return Err(e400("the review tree needs at least one rung")); }
            let mut seen = HashSet::new();
            for (i, w) in tree.iter().enumerate() {
                if w != "council" && w != "wait-for-reset" && !valid_model_name(w) { return Err(e400(format!("invalid rung {w:?}"))); }
                if !seen.insert(w.as_str()) { return Err(e400(format!("rung {w:?} appears twice"))); }
                if w == "wait-for-reset" && i + 1 != tree.len() { return Err(e400("wait-for-reset is always the last rung")); }
            }
            updates.push(("models.review_tree", json!(tree)));
            format!("Tree: {}.", tree.join(" -> "))
        }
        _ => return Err(e400("unknown models action")),
    };
    write_settings_keys(store, &updates, &because)?;
    Ok(json!({"ok": true, "action": action, "said": said}))
}
