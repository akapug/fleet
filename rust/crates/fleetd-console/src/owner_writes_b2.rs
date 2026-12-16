//! Final 17 `POST /api/owner/*` Owner Door write handlers (Batch 2).
//!
//! Every file read uses `owner_reads::{read_regular, read_json_opt}` (symlink-safe, bounded,
//! fail-closed), every rewrite uses `fleetd_infra::fs::replace_atomic` under `LockGuard`, and
//! unknown fields in rewritten records round-trip untouched.

use crate::decisions::DecisionStore;
use crate::owner_reads::{
    load_pieces_off, load_pieces_table, now_epoch, read_json_opt, read_regular, read_settings_map,
    read_skill, read_toggle, valid_word_token, validate_reboot_plan, STORE_SUBDIRS, TOGGLES,
};
use crate::owner_writes::{
    append_jsonl, e400, e409, e503, find_task_mut, lock_for, lock_path_raw as lock_path,
    now_iso as now_ts, plain_text as prose_arg, read_json_obj_or_empty, trim_s as trim_str,
    write_atomic_bytes, write_json_atomic, WriteRes,
};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_seats::lifecycle::parse_until;
use fleetd_seats::wake::rest;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_ALLOW_KEYS: &[&str] = &["models.rank_gap"];
const MAX_FAST_HOURS: f64 = 168.0;
const OWNER_REST_LABEL: &str = "the owner door's rest";

pub(crate) fn handle_post(store: &DecisionStore, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
    let res = match path {
        "/api/owner/modules/loo" => post_modules_loo(store, payload),
        "/api/owner/modules/preset" => post_modules_preset(store, payload),
        "/api/owner/modules/switch" => post_modules_switch(store, payload),
        "/api/owner/piece" => post_piece(store, payload),
        "/api/owner/projects/state" => post_projects_state(store, payload),
        "/api/owner/projects/team" => post_projects_team(store, payload),
        "/api/owner/prune" => post_prune(store, payload),
        "/api/owner/reboot-plan" => post_reboot_plan(store, payload),
        "/api/owner/seat" => post_seat(store, payload),
        "/api/owner/seat/rename" => post_seat_rename(store, payload),
        "/api/owner/settings" => post_settings(store, payload),
        "/api/owner/ship/mode" => post_ship_mode(store, payload),
        "/api/owner/skill" => post_skill(store, payload),
        "/api/owner/store/confirm" => post_store_review(store, payload, true),
        "/api/owner/store/reject" => post_store_review(store, payload, false),
        "/api/owner/task/comment" => post_task_comment(store, payload),
        "/api/owner/toggle" => post_toggle(store, payload),
        _ => return None,
    };
    Some(match res { Ok(v) => (200, v), Err(e) => e })
}

fn valid_name_word(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 200 && b[0].is_ascii_alphanumeric() && !s.contains("..")
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'@' | b':' | b'+' | b'-'))
}
fn compact_stamp() -> String { now_ts().replace(['-', ':'], "") }
fn rand_hex4() -> String { random_bytes::<4>().map(|b| hex_encode(&b)).unwrap_or_else(|_| "00000000".into()) }
fn str_f<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }
fn opt_trim<'a>(p: &'a Map<String, Value>, k: &str) -> Option<&'a str> { p.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) }
fn arr_clone(v: Option<&Value>) -> Vec<Value> { v.and_then(Value::as_array).cloned().unwrap_or_default() }
fn obj_clone(v: Option<&Value>) -> Map<String, Value> { v.and_then(Value::as_object).cloned().unwrap_or_default() }
fn str_array(v: Option<&Value>) -> Vec<String> { v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() }
fn opt_bool(payload: &Map<String, Value>, field: &str, msg: &str) -> Result<Option<bool>, (u16, Value)> {
    match payload.get(field) { None | Some(Value::Null) => Ok(None), Some(Value::Bool(b)) => Ok(Some(*b)), _ => Err(e400(msg)) }
}
fn lock_rel(store: &DecisionStore, rel: &str) -> Result<fleetd_infra::fs::LockGuard, (u16, Value)> { lock_path(&store.global_dir().join(rel)).map_err(e503) }
/// The seat domain a hand-ender acts through, over this door's roots, with the machine DM door the wall door's
/// take-back posts its one row through (the front binds the same door to its seats duty).
fn seat_duty(store: &DecisionStore) -> fleetd_seats::SeatsDuty {
    let chat = fleetd_chat::store::ChatStore::new(store.chat_dir(), store.state_root());
    let door = chat.clone();
    let tell = move |to: &str, text: &str, key: &str| -> Result<(), String> {
        let seed = fleetd_chat::agreement::load_machine_seed(&door).map_err(|e| format!("the machine key does not read: {e}"))?;
        let lane = door.resolve_dm_target(&fleetd_chat::store::dm_room(to)).map_err(|e| e.to_string())?;
        fleetd_chat::post::machine_row(&door, &lane, "bones", text, seed.as_ref(), Some(key)).map(|_| ()).map_err(|e| e.to_string())
    };
    fleetd_seats::SeatsDuty::new(store.global_dir(), store.state_root(), Some(store.chat_dir().to_path_buf()))
        .with_seat_tell(std::sync::Arc::new(tell))
}
fn base_state(baseline: &Map<String, Value>, p: &str) -> &'static str { if baseline.get(p).and_then(Value::as_str) == Some("off") { "off" } else { "on" } }
fn save_loo(store: &DecisionStore, doc: &Value, row: &Value) -> Result<(), (u16, Value)> {
    write_json_atomic(&store.global_dir().join(".state/modules-loo.json"), doc)?;
    append_jsonl(&store.global_dir().join(".state/modules-loo.jsonl"), row)
}
fn append_settings_ledger(store: &DecisionStore, key: &str, value: &Value, because: &str) -> Result<(), (u16, Value)> {
    append_jsonl(&store.global_dir().join("settings-ledger.jsonl"), &json!({"ts": now_ts(), "key": key, "value": value, "because": because, "by": store.owner_name(), "door": "web"}))
}

fn core_pieces_set(pieces: &Map<String, Value>, settings: &Map<String, Value>) -> BTreeSet<String> {
    let mut core: BTreeSet<String> = str_array(settings.get("modules.core")).into_iter().collect();
    core.extend(pieces.iter().filter(|(_, r)| str_f(r, "kind") == Some("foundation")).map(|(id, _)| id.clone()));
    core
}

fn check_no_active_loo(store: &DecisionStore) -> Result<(), (u16, Value)> {
    if let Ok(Some((v, _))) = read_json_opt(&store.global_dir().join(".state/modules-loo.json"), store.max_bytes()) {
        if str_f(&v, "state") == Some("active") {
            return Err(e409(format!("leave-one-out run {} is active; stop it first", str_f(&v, "run").unwrap_or("active")), "stale"));
        }
    }
    Ok(())
}

fn apply_off_targets(store: &DecisionStore, targets: &BTreeMap<String, &str>, because: &str) -> Result<Vec<String>, (u16, Value)> {
    let (mut off, ts, mut changed) = (load_pieces_off(store).map_err(e503)?, now_ts(), Vec::new());
    for (piece, target) in targets {
        let was_off = off.contains_key(piece);
        match *target {
            "off" if !was_off => {
                off.insert(piece.clone(), json!({"by": store.owner_name(), "ts": ts, "because": because, "run": format!("switch-{}", rand_hex4())}));
                changed.push(piece.clone());
            }
            "on" | "default" if was_off => { off.remove(piece); changed.push(piece.clone()); }
            _ => {}
        }
    }
    write_json_atomic(&store.global_dir().join("pieces/off.json"), &Value::Object(off))?;
    Ok(changed)
}

fn post_modules_switch(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (piece, state, expected) = (trim_str(payload.get("piece")), trim_str(payload.get("state")), trim_str(payload.get("expected")));
    if !matches!(state, "on" | "off" | "default") { return Err(e400("state must be one of on/off/default")); }
    if !matches!(expected, "on" | "off") { return Err(e400("expected must be on or off")); }
    let _guard = lock_rel(store, "pieces/off.json.lock")?;
    check_no_active_loo(store)?;
    let pieces = load_pieces_table(store).map_err(e503)?;
    if !pieces.contains_key(piece) { return Err(e400(format!("no declared piece {piece:?}"))); }
    let settings = read_settings_map(store).map_err(e503)?;
    if core_pieces_set(&pieces, &settings).contains(piece) { return Err(e400(format!("{piece} cannot be switched here: core, always on"))); }
    let current = if load_pieces_off(store).map_err(e503)?.contains_key(piece) { "off" } else { "on" };
    if current != expected { return Err(e409(format!("{piece} is {current} now, not {expected}: re-read before switching"), "stale")); }
    let because = prose_arg(payload.get("because"), 2000).unwrap_or_else(|| format!("console: {piece} {state}"));
    apply_off_targets(store, &BTreeMap::from([(piece.to_owned(), state)]), &because)?;
    let new_state = if state == "off" { "off" } else { "on" };
    Ok(json!({"ok": true, "said": format!("Switched {piece} to {new_state}."), "piece": {"id": piece, "state": new_state}}))
}

fn post_modules_preset(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let name = trim_str(payload.get("name"));
    let _guard = lock_rel(store, "pieces/off.json.lock")?;
    check_no_active_loo(store)?;
    let (pieces, settings) = (load_pieces_table(store).map_err(e503)?, read_settings_map(store).map_err(e503)?);
    let spec = str_array(settings.get("modules.presets")).into_iter()
        .find_map(|w| w.split_once('=').filter(|(p, _)| p.trim() == name).map(|(_, s)| s.to_owned()))
        .ok_or_else(|| e400(format!("no preset {name:?}")))?;
    let mut pairs = Vec::new();
    for pair in spec.split(',').filter(|s| !s.is_empty()) {
        let Some((k, v)) = pair.split_once(':') else { return Err(e400(format!("malformed preset entry {pair:?}"))); };
        let target = v.trim();
        if !matches!(target, "on" | "off" | "default") { return Err(e400(format!("invalid preset target {target:?}"))); }
        pairs.push((k.trim().to_owned(), target.to_owned()));
    }
    let core = core_pieces_set(&pieces, &settings);
    let targets: BTreeMap<String, &str> = pairs.iter().filter(|(k, _)| pieces.contains_key(k) && !core.contains(k)).map(|(k, v)| (k.clone(), v.as_str())).collect();
    let because = prose_arg(payload.get("because"), 2000).unwrap_or_else(|| format!("console: preset {name}"));
    let changed = apply_off_targets(store, &targets, &because)?;
    Ok(json!({"ok": true, "preset": name, "changed": changed, "said": format!("Applied the preset {name}.")}))
}

fn loo_step_targets(mode: &str, seq: &[String], baseline: &Map<String, Value>, step: usize) -> BTreeMap<String, &'static str> {
    seq.iter().enumerate().map(|(idx, piece)| {
        let base = base_state(baseline, piece);
        let target = if step == 0 { if mode == "only-one" { "off" } else { base } } else {
            match mode {
                "cumulative" => if idx < step { "off" } else { base },
                "only-one" => if idx + 1 == step { "on" } else { "off" },
                _ => if idx + 1 == step { "off" } else { base },
            }
        };
        (piece.clone(), target)
    }).collect()
}

fn finish_loo_run(store: &DecisionStore, doc: &mut Value, seq: &[String], baseline: &Map<String, Value>, end_reason: &str, ledger_row: &Value) -> Result<(), (u16, Value)> {
    let active_run = str_f(doc, "run").unwrap_or("");
    let restore: BTreeMap<String, &str> = seq.iter().map(|p| (p.clone(), base_state(baseline, p))).collect();
    let tag = if end_reason == "done" { "done" } else { "stop" };
    apply_off_targets(store, &restore, &format!("{active_run}: {tag} restore"))?;
    doc["state"] = json!("ended");
    doc["active"] = json!(false);
    doc["ended"] = json!(now_ts());
    doc["end_reason"] = json!(end_reason);
    save_loo(store, doc, ledger_row)
}

fn post_modules_loo(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let action = trim_str(payload.get("action"));
    if !matches!(action, "start" | "next" | "record" | "stop") { return Err(e400("action must be start, next, record or stop")); }
    let _guard = lock_rel(store, ".state/modules-loo.json.lock")?;
    let current = read_json_opt(&store.global_dir().join(".state/modules-loo.json"), store.max_bytes()).map_err(e503)?.map(|(d, _)| d);
    if action == "start" {
        if let Some(cur) = current.as_ref().filter(|c| str_f(c, "state") == Some("active")) {
            return Err(e409(format!("run {} is active: stop it first", str_f(cur, "run").unwrap_or("")), "stale"));
        }
        let mode = match opt_trim(payload, "mode") {
            None => "single",
            Some(m) if matches!(m, "single" | "cumulative" | "leave-one-out" | "only-one") => m,
            Some(m) => return Err(e400(format!("unsupported mode {m:?}"))),
        };
        let (pieces, settings, off) = (load_pieces_table(store).map_err(e503)?, read_settings_map(store).map_err(e503)?, load_pieces_off(store).map_err(e503)?);
        let core = core_pieces_set(&pieces, &settings);
        let mut seq = Vec::new();
        if let Some(req_pieces) = payload.get("pieces") {
            let list: Vec<&str> = match req_pieces {
                Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
                Value::String(s) => vec![s.as_str()],
                _ => return Err(e400("pieces must be a list of piece ids")),
            };
            for p in list.into_iter().map(str::trim) {
                if !pieces.contains_key(p) || core.contains(p) { return Err(e400(format!("{p:?} is not a switchable piece"))); }
                if !seq.iter().any(|x| x == p) { seq.push(p.to_owned()); }
            }
        } else {
            seq.extend(pieces.keys().filter(|id| !core.contains(id.as_str()) && !off.contains_key(id.as_str())).cloned());
        }
        if seq.is_empty() { return Err(e400("no switchable piece to run over")); }
        let baseline: Map<String, Value> = seq.iter().map(|id| (id.clone(), json!(if off.contains_key(id) { "off" } else { "on" }))).collect();
        let run = format!("loo-{}-{}", compact_stamp(), rand_hex4());
        let because = prose_arg(payload.get("because"), 2000).unwrap_or_else(|| format!("console {mode} run"));
        apply_off_targets(store, &loo_step_targets(mode, &seq, &baseline, 0), &format!("{run}: step 0 (control)"))?;
        let doc = json!({"schema": 1, "run": run, "state": "active", "active": true, "mode": mode, "sequence": seq, "step": 0, "baseline": baseline, "started": now_ts(), "who": store.owner_name(), "because": because, "rows": []});
        save_loo(store, &doc, &json!({"ts": now_ts(), "kind": "start", "run": doc["run"], "step": 0, "mode": mode}))?;
        return Ok(json!({"ok": true, "said": format!("Started leave-one-out run {}.", str_f(&doc, "run").unwrap_or("")), "loo": doc}));
    }
    let mut doc = current.filter(|d| str_f(d, "state") == Some("active")).ok_or_else(|| e409("no run is active", "stale"))?;
    let active_run = str_f(&doc, "run").unwrap_or("").to_owned();
    if let Some(req_run) = opt_trim(payload, "run").filter(|r| *r != active_run) {
        return Err(e409(format!("run {active_run} is active, not {req_run}"), "stale"));
    }
    let cur_step = doc.get("step").and_then(Value::as_u64).unwrap_or(0) as usize;
    if let Some(req_step) = payload.get("step").filter(|r| r.as_u64() != Some(cur_step as u64)) {
        return Err(e409(format!("the run is at step {cur_step}, not {req_step}"), "stale"));
    }
    let (seq, baseline, mode) = (str_array(doc.get("sequence")), obj_clone(doc.get("baseline")), str_f(&doc, "mode").unwrap_or("single").to_owned());
    match action {
        "record" => {
            let result = match opt_trim(payload, "result") {
                None => "note",
                Some(r) if matches!(r, "ok" | "degraded" | "broken" | "note") => r,
                Some(r) => return Err(e400(format!("result must be ok, degraded, broken or note, not {r:?}"))),
            };
            let entry = json!({
                "ts": now_ts(), "run": active_run, "kind": "record", "step": cur_step,
                "piece": (cur_step > 0).then(|| seq.get(cur_step - 1).cloned()).flatten(),
                "result": result, "note": trim_str(payload.get("note")),
                "measure": payload.get("measure").cloned().unwrap_or(Value::Null), "who": store.owner_name(),
            });
            let mut rows = arr_clone(doc.get("rows"));
            rows.push(entry.clone());
            doc["rows"] = Value::Array(rows);
            save_loo(store, &doc, &entry)?;
            Ok(json!({"ok": true, "said": format!("Recorded {result} for step {cur_step}."), "loo": doc}))
        }
        "next" => {
            let nxt = cur_step + 1;
            if nxt > seq.len() {
                finish_loo_run(store, &mut doc, &seq, &baseline, "done", &json!({"ts": now_ts(), "kind": "end", "run": active_run, "reason": "done"}))?;
                return Ok(json!({"ok": true, "said": format!("Finished run {active_run} and restored baseline."), "loo": doc}));
            }
            apply_off_targets(store, &loo_step_targets(&mode, &seq, &baseline, nxt), &format!("{active_run}: step {nxt}"))?;
            doc["step"] = json!(nxt);
            save_loo(store, &doc, &json!({"ts": now_ts(), "kind": "step", "run": active_run, "step": nxt, "piece": seq[nxt - 1]}))?;
            Ok(json!({"ok": true, "said": format!("Advanced {active_run} to step {nxt}."), "loo": doc}))
        }
        "stop" => {
            finish_loo_run(store, &mut doc, &seq, &baseline, "stopped", &json!({"ts": now_ts(), "kind": "stop", "run": active_run}))?;
            Ok(json!({"ok": true, "said": format!("Stopped run {active_run} and restored baseline."), "loo": doc}))
        }
        _ => Err(e400("invalid action")),
    }
}

fn post_piece(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (name, action) = (trim_str(payload.get("name")), trim_str(payload.get("action")));
    if !matches!(action, "uninstall" | "restore") { return Err(e400("action is uninstall or restore")); }
    let because = prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("say why: a switch without a reason is unreadable by the next person"))?;
    let _guard = lock_rel(store, "pieces/off.json.lock")?;
    let pieces = load_pieces_table(store).map_err(e503)?;
    let row = pieces.get(name).and_then(Value::as_object).ok_or_else(|| e400(format!("{name} is not a piece")))?;
    if row.get("kind").and_then(Value::as_str) == Some("foundation") { return Err(e400(format!("Not done: {name} is a foundation piece"))); }
    let (off_path, mut off) = (store.global_dir().join("pieces/off.json"), load_pieces_off(store).map_err(e503)?);
    if action == "uninstall" {
        if off.contains_key(name) { return Ok(json!({"ok": true, "said": format!("{name} is already uninstalled.")})); }
        let dependents: Vec<&str> = pieces.iter()
            .filter(|(o, r)| o.as_str() != name && !off.contains_key(o.as_str()) && r.get("needs").and_then(Value::as_array).is_some_and(|n| n.iter().any(|x| x.as_str() == Some(name))))
            .map(|(o, _)| o.as_str()).collect();
        if !dependents.is_empty() { return Err(e400(format!("Not done: needed by {}", dependents.join(", ")))); }
        let (run, ts) = (format!("run-{}-{}", compact_stamp(), rand_hex4()), now_ts());
        off.insert(name.to_owned(), json!({"run": run, "ts": ts, "by": "owner:web", "because": because}));
        write_json_atomic(&store.global_dir().join("pieces/runs").join(format!("{run}.json")), &json!({"run": run, "piece": name, "action": "uninstall", "because": because, "by": "owner:web", "ts": ts, "row": row}))?;
        write_json_atomic(&off_path, &Value::Object(off))?;
        return Ok(json!({"ok": true, "said": format!("Uninstalled {name} (run {run}). Put it back from the same switch."), "run": run, "lines": [format!("marked {name} off in pieces/off.json")]}));
    }
    let run = off.get(name).and_then(|o| str_f(o, "run")).filter(|s| !s.is_empty()).map(str::to_owned)
        .ok_or_else(|| e400(format!("{name} is installed; nothing to put back")))?;
    let missing: Vec<&str> = row.get("needs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|n| off.contains_key(*n)).collect();
    if !missing.is_empty() { return Err(e400(format!("Not done: requires {} to be installed first", missing.join(", ")))); }
    off.remove(name);
    write_json_atomic(&off_path, &Value::Object(off))?;
    write_json_atomic(&store.global_dir().join("pieces/runs").join(format!("{run}-restore.json")), &json!({"run": run, "piece": name, "action": "restore", "because": because, "by": "owner:web", "ts": now_ts()}))?;
    Ok(json!({"ok": true, "said": format!("Put {name} back (run {run})."), "run": run, "lines": [format!("restored {name} from run {run}")]}))
}

fn edit_project_registry(store: &DecisionStore, name: &str, f: impl FnOnce(&mut Map<String, Value>) -> WriteRes) -> WriteRes {
    let link = store.global_dir().join("registry.json");
    let reg_path = fleetd_infra::fs::shared_target(&link).map_err(|e| e503(format!("{}: {e}", link.display())))?;
    let global = reg_path.parent().ok_or_else(|| e503("registry projection has no parent directory"))?;
    let _guard = lock_path(&global.join(".state").join("registry.lock")).map_err(e503)?;
    let mut reg = read_json_obj_or_empty(&reg_path, store.max_bytes(), "registry.json is not a JSON object")?;
    let proj = reg.get_mut("projects").and_then(Value::as_object_mut).and_then(|p| p.get_mut(name)).and_then(Value::as_object_mut)
        .ok_or_else(|| e400(format!("no such project: {name}")))?;
    let out = f(proj)?;
    write_json_atomic(&reg_path, &Value::Object(reg))?;
    Ok(out)
}

fn post_projects_state(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (name, colour) = (trim_str(payload.get("name")), trim_str(payload.get("colour")));
    if !valid_name_word(name) || !matches!(colour, "green" | "yellow" | "orange" | "red" | "clear") {
        return Err(e400("name and a colour (green, yellow, orange, red, clear) are required"));
    }
    let reason = prose_arg(payload.get("reason"), 2000);
    if colour != "clear" && reason.is_none() { return Err(e400("a colour needs a reason: what decided it, and what would change it back")); }
    edit_project_registry(store, name, |proj| {
        if colour == "clear" { proj.insert("state".into(), Value::Null); proj.remove("colour"); } else {
            proj.insert("colour".into(), json!(colour));
            proj.insert("state".into(), json!({"colour": colour, "reason": reason.unwrap_or_default(), "by": store.owner_name(), "ts": now_ts()}));
        }
        Ok(json!({"ok": true, "name": name, "colour": colour, "said": format!("Project {name} state set to {colour}.")}))
    })
}

fn parse_word_list(payload: &Map<String, Value>, field: &str) -> Result<Vec<String>, (u16, Value)> {
    let Some(v) = payload.get(field).filter(|v| !v.is_null()) else { return Ok(Vec::new()); };
    let arr = v.as_array().ok_or_else(|| e400(format!("{field} is a list of seat words")))?;
    arr.iter().map(|item| {
        let s = item.as_str().map(str::trim).ok_or_else(|| e400(format!("{field} is a list of seat words")))?;
        if !valid_name_word(s) { return Err(e400(format!("{field} contains invalid token {s:?}"))); }
        Ok(s.to_owned())
    }).collect()
}

fn parse_seat_role_pairs(items: &[String], field: &str) -> Result<Vec<(String, String)>, (u16, Value)> {
    items.iter().map(|item| item.split_once(':').filter(|(s, r)| valid_word_token(s) && valid_word_token(r))
        .map(|(s, r)| (s.to_owned(), r.to_owned())).ok_or_else(|| e400(format!("{field} entry {item:?} must be SEAT:ROLE")))).collect()
}

/// His team for a project (gen3 ownerweb.projects_team_route, which ran gen 1's `fleet team set P --expect V ... --apply`):
/// written by the one team writer (`fleetd_seats::team::write_team`) into the authored file the lead reader reads, as the
/// owner, compare-and-set on the version his card showed. An added member is SEAT:ROLE:FAMILY; `no_lead` lets the team
/// name nobody lead. The registry projection is never written: the publish rebuilds it and no reader takes a team from it.
fn post_projects_team(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    use fleetd_seats::team::{self, TeamWrite, WriteRefusal};
    let (name, reason, expect) = (trim_str(payload.get("name")), prose_arg(payload.get("reason"), 2000), payload.get("expect").filter(|v| !v.is_boolean()).and_then(Value::as_u64));
    let (Some(reason), Some(expect)) = (reason, expect) else {
        return Err(e400("name, expect (the version the card showed) and a reason are required"));
    };
    if !valid_name_word(name) { return Err(e400("name, expect (the version the card showed) and a reason are required")); }
    let (add, remove, role) = (parse_word_list(payload, "add")?, parse_word_list(payload, "remove")?, parse_word_list(payload, "role")?);
    if add.is_empty() && remove.is_empty() && role.is_empty() { return Err(e400("nothing to change: add, remove or role")); }
    let roles: Vec<String> = parse_seat_role_pairs(&role, "role")?.into_iter().map(|(s, r)| format!("{s}:{r}")).collect();
    let no_lead = match payload.get("no_lead") { None | Some(Value::Null) => false, Some(Value::Bool(b)) => *b, Some(_) => return Err(e400("no_lead must be true or false")) };
    let global = store.global_dir();
    let policy = team::home_policy(global).map_err(e503)?;
    // A team the reader cannot read (malformed) is replaced from no members; the writer checks the version it carries.
    let base = team::team_of(global, name, &policy).ok().flatten().map(|t| t.members).unwrap_or_default();
    let members = team::edit(&base, &add, &remove, &roles).map_err(e400)?;
    let write = TeamWrite { key: name, expect: i64::try_from(expect).unwrap_or(i64::MAX), members: &members, by: store.owner_name(), reason: &reason, no_lead, apply: true, lock_wait: std::time::Duration::from_secs(2) };
    match team::write_team(global, &write, &policy) {
        Ok(done) => {
            let v = done.team.v;
            Ok(json!({"ok": true, "name": name, "team_v": v, "team": {"v": v, "members": done.team.members}, "lines": team::diff(&base, &done.team.members), "said": format!("Updated team for {name} to v{v}.")}))
        }
        Err(WriteRefusal::Stale { now, said }) => Err((409, json!({"error": format!("team version conflict: {said}"), "code": "stale", "team_v": now}))),
        Err(WriteRefusal::Invalid(why)) => Err(e400(why)),
        Err(WriteRefusal::Busy(why) | WriteRefusal::Unread(why)) => Err(e503(why)),
    }
}

fn post_prune(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let sid = trim_str(payload.get("sid"));
    if sid.len() < 4 || sid.len() > 64 || !sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return Err(e400("sid is a session id"));
    }
    let preset = match opt_trim(payload, "preset") {
        None => "lean",
        Some(p) if matches!(p, "lean" | "window20k" | "window") => p,
        Some(p) => return Err(e400(format!("preset must be lean, window20k or window, not {p:?}"))),
    };
    let tokens = match payload.get("tokens") {
        None | Some(Value::Null) => None,
        Some(v) if !v.is_boolean() => Some(v.as_u64().filter(|&n| n > 0).ok_or_else(|| e400("tokens must be a positive integer"))? as usize),
        _ => return Err(e400("tokens must be a positive integer")),
    };
    if preset == "window" && tokens.is_none() { return Err(e400("tokens is required for window preset")); }
    let dry = opt_bool(payload, "dry", "dry must be true or false")?.unwrap_or(false);
    let cat = read_json_opt(&store.global_dir().join("session-catalog.json"), store.max_bytes()).map_err(e503)?
        .ok_or_else(|| e400(format!("no such session: {sid}")))?.0;
    let row = cat.get("rows").and_then(Value::as_array)
        .and_then(|rows| rows.iter().find(|r| str_f(r, "sid") == Some(sid) || str_f(r, "id") == Some(sid)))
        .or_else(|| cat.get("sessions").and_then(Value::as_object).and_then(|m| m.get(sid)))
        .ok_or_else(|| e400(format!("no such session: {sid}")))?;
    let src_path = str_f(row, "path").filter(|s| !s.is_empty()).ok_or_else(|| e400(format!("session {sid} has no transcript path")))?;
    let src_bytes = read_regular(Path::new(src_path), store.max_bytes()).map_err(e503)?
        .ok_or_else(|| e400(format!("transcript for {sid} does not exist")))?;
    let src_text = String::from_utf8(src_bytes).map_err(|_| e503("transcript is not valid UTF-8"))?;
    let all_lines: Vec<&str> = src_text.lines().filter(|l| !l.trim().is_empty()).collect();
    let (total_lines, est_tokens) = (all_lines.len(), src_text.len().div_ceil(4));
    let token_budget = match preset { "window" => tokens.unwrap_or(20_000), "window20k" => 20_000, _ => (est_tokens / 2).max(1) };
    let (mut kept_rev, mut used) = (Vec::new(), 0usize);
    for line in all_lines.iter().rev() {
        let lt = line.len().div_ceil(4);
        if !kept_rev.is_empty() && used + lt > token_budget { break; }
        kept_rev.push(*line);
        used += lt;
    }
    kept_rev.reverse();
    let kept_lines = kept_rev.len();
    let estimate = json!({"lines": total_lines, "bytes": src_text.len(), "estimated_tokens": est_tokens, "kept_lines": kept_lines, "dropped_lines": total_lines.saturating_sub(kept_lines), "kept_tokens": used});
    if dry { return Ok(json!({"ok": true, "dry": true, "sid": sid, "preset": preset, "estimate": estimate, "said": format!("Preview ready for {sid}.")})); }
    let new_sid = format!("{sid}-pruned-{}", rand_hex4());
    let copy_path = store.global_dir().join("pruned-sessions").join(format!("{new_sid}.jsonl"));
    let mut out_body = kept_rev.join("\n");
    if !out_body.is_empty() { out_body.push('\n'); }
    let _guard = lock_rel(store, "pruned-sessions/.index.lock")?;
    let idx_path = store.global_dir().join("pruned-sessions/index.json");
    let mut idx = read_json_obj_or_empty(&idx_path, store.max_bytes(), "pruned-sessions/index.json is malformed")?;
    idx.insert(new_sid.clone(), json!({"source_sid": sid, "preset": preset, "path": copy_path.display().to_string(), "ts": now_ts(), "by": store.owner_name()}));
    write_atomic_bytes(&copy_path, out_body.as_bytes(), 0o600)?;
    write_json_atomic(&idx_path, &Value::Object(idx))?;
    Ok(json!({"ok": true, "dry": false, "sid": sid, "new_sid": new_sid, "copy_path": copy_path.display().to_string(), "preset": preset, "estimate": estimate, "said": format!("Created pruned copy {new_sid} from {sid}; original untouched.")}))
}

fn post_reboot_plan(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let action = trim_str(payload.get("action"));
    let _guard = lock_rel(store, ".state/reboot-plan.lock")?;
    let path = store.global_dir().join("reboot-plan.json");
    if action == "clear" {
        if !path.exists() { return Ok(json!({"ok": true, "said": "There was no plan to clear."})); }
        let aside = store.global_dir().join(format!("reboot-plan.json.cleared-{}", compact_stamp()));
        fs::rename(&path, &aside).map_err(|e| e503(format!("cannot clear reboot plan: {e}")))?;
        return Ok(json!({"ok": true, "said": "Cleared. The next reboot brings back every seat that was up.", "aside": aside.display().to_string()}));
    }
    if action != "save" { return Err(e400("action is \"save\" or \"clear\"")); }
    let preset = trim_str(payload.get("preset"));
    let others = match preset { "as-is" => "resume", "standing" | "leads" | "down" => "down", _ => return Err(e400("the preset is one of as-is, down, leads, standing")) };
    let seats_obj = payload.get("seats").and_then(Value::as_object).filter(|m| !m.is_empty()).ok_or_else(|| e400("each seat is resume, idle or down"))?;
    let (mut folded, mut clean_seats) = (HashSet::new(), Map::new());
    for (s, c) in seats_obj {
        let choice = c.as_str().filter(|v| matches!(*v, "resume" | "idle" | "down")).ok_or_else(|| e400("each seat is resume, idle or down"))?;
        if s.is_empty() || s.trim() != s || !folded.insert(s.to_ascii_lowercase()) { return Err(e400("each seat is resume, idle or down")); }
        clean_seats.insert(s.clone(), json!(choice));
    }
    read_json_opt(&path, store.max_bytes()).map_err(|why| e503(format!("Not saved: the record did not read ({why})")))?;
    let mut known_seats = BTreeSet::new();
    if let Ok(entries) = fs::read_dir(store.state_root().join("seats")) {
        known_seats.extend(entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).filter_map(|p| p.file_stem()?.to_str().map(str::to_owned)));
    }
    if known_seats.is_empty() {
        return Err(e503("Not saved: the seat census the card lists is not bound in this fleetd; the plan record reads, its seats do not"));
    }
    let stray: Vec<&str> = clean_seats.keys().filter(|s| !known_seats.contains(s.as_str())).map(String::as_str).collect();
    if !stray.is_empty() { return Err(e400(format!("not a seat on the card: {}", stray.join(", ")))); }
    let edited = clean_seats.values().any(|v| v.as_str() != Some(others));
    let plan = json!({"v": 1, "preset": preset, "others": others, "edited": edited, "seats": Value::Object(clean_seats), "by": format!("{} (web)", store.owner_name()), "saved_at": now_epoch(), "used_at": Value::Null, "used_epoch": Value::Null, "used_boot": Value::Null});
    validate_reboot_plan(&plan).map_err(|why| e400(format!("Not saved: {why}")))?;
    write_json_atomic(&path, &plan)?;
    Ok(json!({"ok": true, "said": "Saved. The next reboot's wake follows this plan once."}))
}

fn load_seat_doc(store: &DecisionStore, path: &Path, seat: &str) -> Result<Map<String, Value>, (u16, Value)> {
    match read_json_opt(path, store.max_bytes()).map_err(e503)? {
        Some((Value::Object(m), _)) => Ok(m),
        None => Err(e400(format!("no such seat: {seat}"))),
        Some(_) => Err(e503(format!("seat record {seat} is malformed"))),
    }
}

/// Run one of the owner's seat verbs (gen3 ownerweb.py `seat_route`, `launch_route`) -> Ok only when the verb took it. Its own
/// words stay off the page, as gen3 kept them (local paths, launch detail).
pub(crate) fn run_seat_verb(store: &DecisionStore, words: &[&str], not_done: &str, refused: &str) -> Result<(), (u16, Value)> {
    match ask_seat_verb(store, words, not_done)? {
        (0, _) => Ok(()),
        (rc, _) => Err(verb_refused(format!("{not_done}: {refused} (exit {rc}). Nothing was bypassed."))),
    }
}

fn verb_refused(why: String) -> (u16, Value) { (400, json!({"error": why, "code": "refused"})) }

/// The owner's seat verb's exit code and words, or why there are none: a door with no verb ran nothing.
fn ask_seat_verb(store: &DecisionStore, words: &[&str], not_done: &str) -> Result<(i64, String), (u16, Value)> {
    let verb = store.seat_verb().ok_or_else(|| verb_refused(format!("{not_done}: this door has no seat verb bound")))?;
    verb(words).ok_or_else(|| (503, json!({"error": "Outcome UNKNOWN: the command did not answer in time. Look at Seats before pressing again.", "code": "unknown"})))
}

fn post_seat(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (seat, action) = (trim_str(payload.get("seat")), trim_str(payload.get("action")));
    if !valid_word_token(seat) { return Err(e400("seat is not a valid seat name")); }
    if !matches!(action, "rest" | "end-rest" | "hold" | "unhold" | "resume" | "relaunch" | "archive" | "unarchive") {
        return Err(e400("action is rest, hold, unhold, resume, relaunch, end-rest, archive or unarchive"));
    }
    let seat_path = store.state_root().join("seats").join(format!("{seat}.json"));
    let _guard = lock_path(&store.state_root().join("seats/.seat-ops.lock")).map_err(e503)?;
    load_seat_doc(store, &seat_path, seat)?;
    let (global, now) = (store.global_dir(), now_epoch() as f64);
    crate::seat_rest::import_legacy(store, now).map_err(e503)?;
    match action {
        "rest" | "hold" => {
            let because = if action == "hold" { rest::HOLD_BECAUSE.to_owned() } else { prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("because is the required reason for this rest"))? };
            let until = match payload.get("until") {
                None | Some(Value::Null) => None,
                Some(Value::String(u)) if u.trim().is_empty() => None,
                Some(Value::String(u)) => match parse_until(u, now) { (Some(t), _) => Some(t), (None, why) => return Err(e400(why.unwrap_or_else(|| "until is a duration or UTC instant".to_owned()))) },
                _ => return Err(e400("until is a duration or UTC instant")),
            };
            let rec = rest::mark(global, seat, &because, store.owner_name(), "owner", until, now).map_err(|why| (409, json!({"error": why})))?;
            drop(_guard);
            let (said, notes, outcome) = match store.rest_door() {
                None => (format!("Rest recorded for {seat}. Nothing was stopped: this door has no seat domain bound, so the record alone holds its wakers."), Vec::new(), Value::Null),
                Some(press) => {
                    let at = press(seat, true, OWNER_REST_LABEL);
                    let mut notes = arr_clone(at.get("notes"));
                    notes.extend(str_f(&at, "said").map(|s| json!(s)));
                    let said = match str_f(&at, "sentence") {
                        Some(s) => format!("Rest recorded for {seat}. {s}"),
                        None => format!("Rest recorded for {seat}; it could not be proven at rest (see the note)."),
                    };
                    (said, notes, at["outcome"].clone())
                }
            };
            Ok(json!({"ok": true, "seat": seat, "action": action, "until": until, "rest": rest::phrase(&rec), "at_rest": outcome, "said": said, "notes": notes}))
        }
        "end-rest" | "unhold" => {
            // THE PANE IS READ BEFORE A HOLD ENDS (12-15): a rest ended while the pane stands on its CLI's own question
            // lets the next wake's Enter pick an option. `fleet seat rest --end` runs the same hand-ender, which also
            // takes back the seat's unread rest note and releases a wall door's hold, so the two doors cannot differ.
            let duty = seat_duty(store);
            match duty.rest_end_by_hand(seat, store.owner_name(), "owner", None, None, now).map_err(e503)? {
                fleetd_seats::duty::RestEndOutcome::Refused(asked) => Err(e409(asked, "pane_at_question")),
                fleetd_seats::duty::RestEndOutcome::Done(done) => {
                    let said = std::iter::once(match &done.was {
                        Some(was) => format!("Ended rest for {seat}; it was {}. Nothing was woken.", rest::phrase(was)),
                        None => format!("No rest stood on {seat}; nothing changed."),
                    }).chain(done.lines).chain(done.notes).collect::<Vec<_>>().join(" ");
                    Ok(json!({"ok": true, "seat": seat, "action": action, "said": said}))
                }
            }
        }
        "archive" | "unarchive" => {
            let _archive_guard = crate::seat_card::lock_archive(global).map_err(e503)?;
            let cap = if action == "archive" {
                let because = prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("because is the required reason for this archive"))?;
                fleetd_seats::record::archive_mark(global, seat, &because, store.owner_name(), "owner", now).map_err(|why| e503(format!("Outcome UNKNOWN: {why}")))?;
                "Archive"
            } else {
                fleetd_seats::record::archive_end(global, seat, store.owner_name(), "owner", None, now).map_err(|why| e503(format!("Outcome UNKNOWN: {why}")))?;
                "Unarchive"
            };
            Ok(json!({"ok": true, "seat": seat, "action": action, "said": format!("{cap} accepted for {seat}. Its session and settings were not touched.")}))
        }
        "resume" | "relaunch" => {
            // The verb takes the seat's own locks, so this door's is given back first.
            drop(_guard);
            run_seat_verb(store, &["seat", action, seat], "Not done", &format!("`fleet seat {action}` refused or failed for {seat}"))?;
            let cap = if action == "resume" { "Resume" } else { "Relaunch" };
            Ok(json!({"ok": true, "seat": seat, "action": action, "said": format!("{cap} accepted for {seat}. Whether it is up shows on Seats.")}))
        }
        _ => Err(e400("invalid action")),
    }
}

/// Rename via the terminal's `fleet seat rename SEAT NEW [--apply]` (gen3 ownerweb.py `seat_rename_route`).
/// The pane title changes after the move commits. A nonzero exit can be a warning, not a rollback.
fn post_seat_rename(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (seat, new) = (trim_str(payload.get("seat")), trim_str(payload.get("new")));
    if !valid_word_token(seat) || !valid_word_token(new) { return Err(e400("seat and new must be valid seat names")); }
    let apply = opt_bool(payload, "apply", "apply is true or false")?.unwrap_or(false);
    let mut words = vec!["seat", "rename", seat, new];
    if apply { words.push("--apply"); }
    match ask_seat_verb(store, &words, "Not done")? {
        (0, said) => Ok(json!({"ok": true, "apply": apply, "seat": seat, "new": new, "said": said})),
        // Rename::apply emits this exact first line only after all four reversible steps commit.
        (1, said) if apply && said.lines().next() == Some(format!("fleet seat rename {seat} {new}: renamed").as_str()) => {
            Ok(json!({"ok": true, "apply": true, "seat": seat, "new": new, "said": said, "warning": true}))
        }
        (rc, said) if said.trim().is_empty() => Err(e503(format!("Rename exited {rc}. Check Seats before trying again."))),
        (_, said) => Err(verb_refused(format!("Not done: {said}"))),
    }
}

fn allowed_door_settings_keys(store: &DecisionStore) -> Result<BTreeSet<String>, (u16, Value)> {
    let mut keys: BTreeSet<String> = DEFAULT_ALLOW_KEYS.iter().map(|s| (*s).to_owned()).collect();
    if let Some((Value::Object(doc), _)) = read_json_opt(&store.global_dir().join("owner_door_gen1_keys.json"), store.max_bytes()).map_err(e503)? {
        if let Some(map) = doc.get("keys").and_then(Value::as_object) { keys.extend(map.keys().cloned()); }
    }
    Ok(keys)
}

fn post_settings(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (key, because) = (trim_str(payload.get("key")), prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("key, value (as the verb takes it) and because are required"))?);
    if !valid_word_token(key) { return Err(e400("key, value (as the verb takes it) and because are required")); }
    let val = match payload.get("value") {
        Some(Value::String(s)) if !s.starts_with('-') && s.len() <= 4000 => Value::String(s.clone()),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => v.clone(),
        _ => return Err(e400("key, value (as the verb takes it) and because are required")),
    };
    let project = match payload.get("project") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if p.trim().is_empty() => None,
        Some(Value::String(p)) if valid_word_token(p.trim()) => Some(p.trim().to_owned()),
        _ => return Err(e400("project is a project name")),
    };
    if !allowed_door_settings_keys(store)?.contains(key) {
        return Err((400, json!({"error": format!("CLI-only: {key} is not on the owner-door list"), "code": "not_at_this_door"})));
    }
    let target = match &project {
        Some(p) => store.global_dir().parent().filter(|d| !d.as_os_str().is_empty() && store.global_dir().ends_with("_global")).unwrap_or(store.state_root()).join(p).join("settings.json"),
        None => store.global_dir().join("settings.json"),
    };
    let _guard = lock_for(&target)?;
    let mut map = read_json_obj_or_empty(&target, store.max_bytes(), &format!("{} is not a JSON object", target.display()))?;
    map.insert(key.to_owned(), val.clone());
    write_json_atomic(&target, &Value::Object(map))?;
    append_jsonl(&store.global_dir().join("settings-ledger.jsonl"), &json!({"ts": now_ts(), "key": key, "value": val, "project": project, "because": because, "by": store.owner_name(), "door": "web"}))?;
    Ok(json!({"ok": true, "key": key, "value": val, "said": format!("Set {key}.")}))
}

fn post_ship_mode(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (project, mode) = (trim_str(payload.get("project")), trim_str(payload.get("mode")));
    let because = prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("project, mode (fast or gated) and because are required"))?;
    if !valid_word_token(project) || !matches!(mode, "fast" | "gated") {
        return Err(e400("project, mode (fast or gated) and because are required"));
    }
    let hours = match payload.get("hours") {
        None | Some(Value::Null) => None,
        Some(v) if !v.is_boolean() => Some(v.as_f64().filter(|h| h.is_finite() && *h > 0.0 && *h <= MAX_FAST_HOURS).ok_or_else(|| e400("hours is a positive number"))?),
        _ => return Err(e400("hours is a positive number")),
    };
    let _guard = lock_rel(store, "settings.json.lock")?;
    let mut settings = read_settings_map(store).map_err(e503)?;
    let mut modes = obj_clone(settings.get("ship.mode_by_project"));
    let expires_at = if mode == "fast" { Value::from(now_epoch().saturating_add((hours.unwrap_or(4.0) * 3600.0).round() as i64)) } else { Value::Null };
    modes.insert(project.to_owned(), json!({"mode": mode, "because": because, "by": store.owner_name(), "ts": now_ts(), "expires_at": expires_at}));
    settings.insert("ship.mode_by_project".into(), Value::Object(modes));
    write_json_atomic(&store.global_dir().join("settings.json"), &Value::Object(settings))?;
    Ok(json!({"ok": true, "project": project, "mode": mode, "said": format!("Ship mode for {project} set to {mode}.")}))
}

fn post_skill(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (action, path) = (trim_str(payload.get("action")), trim_str(payload.get("path")));
    if !matches!(action, "toggle" | "take-out") { return Err(e400("action is toggle or take-out")); }
    let row = read_skill(store, path).map_err(|(st, why)| (if st == 404 { 400 } else { st }, json!({"error": why})))?;
    let name = str_f(&row, "name").unwrap_or("");
    if row.get("release").and_then(Value::as_bool) == Some(true) {
        return Err(e400(format!("{name} ships with the release, so the next skills install puts it back; it comes out with a land or a culture change, not here")));
    }
    let cur_path = str_f(&row, "path").unwrap_or(path);
    if action == "toggle" {
        let disabled = row.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        let new_path = if disabled { cur_path.strip_suffix(".disabled").unwrap_or(cur_path).to_owned() } else { format!("{cur_path}.disabled") };
        if fs::symlink_metadata(&new_path).is_ok() { return Err(e409(format!("{new_path} already exists; nothing was renamed"), "exists")); }
        fs::rename(cur_path, &new_path).map_err(|e| e503(format!("cannot rename skill: {e}")))?;
        let state = if disabled { "on" } else { "off" };
        return Ok(json!({"ok": true, "said": format!("Turned {name} {state}."), "path": cur_path, "new_path": new_path, "state": state}));
    }
    let trash = Path::new(str_f(&row, "home").unwrap_or("")).join(".trash");
    fs::create_dir_all(&trash).map_err(|e| e503(format!("cannot create .trash: {e}")))?;
    let base = Path::new(cur_path).file_name().and_then(|n| n.to_str()).unwrap_or(name);
    let dest = trash.join(format!("{}-{}-{base}", compact_stamp(), rand_hex4()));
    if fs::symlink_metadata(&dest).is_ok() { return Err(e409(format!("{} already exists; nothing was moved", dest.display()), "exists")); }
    fs::rename(cur_path, &dest).map_err(|e| e503(format!("cannot move skill to .trash: {e}")))?;
    let dest_str = dest.display().to_string();
    Ok(json!({"ok": true, "said": format!("Moved {name} to {dest_str}; moving it back puts it back."), "path": cur_path, "trash": dest_str}))
}

fn rewrite_frontmatter(text: &str, updates: &[(&str, String)]) -> Option<String> {
    if text.lines().next()?.trim() != "---" { return None; }
    let (mut fm_lines, mut found_end, mut rest_offset, mut pos) = (Vec::new(), false, 0usize, text.find('\n')? + 1);
    for line in text[pos..].split_inclusive('\n') {
        if line.trim() == "---" { found_end = true; rest_offset = pos + line.len(); break; }
        fm_lines.push(line.trim_end_matches(['\r', '\n']).to_owned());
        pos += line.len();
    }
    if !found_end { return None; }
    let mut applied = HashSet::new();
    for line in &mut fm_lines {
        if let Some((key, next)) = line.split_once(':').and_then(|(k, _)| {
            let key = k.trim();
            updates.iter().find(|(uk, _)| *uk == key).map(|(_, val)| (key.to_owned(), format!("{key}: {val}")))
        }) {
            *line = next;
            applied.insert(key);
        }
    }
    fm_lines.extend(updates.iter().filter(|(k, _)| !applied.contains(*k)).map(|(k, v)| format!("{k}: {v}")));
    Some(format!("---\n{}---\n{}", fm_lines.iter().map(|l| format!("{l}\n")).collect::<String>(), &text[rest_offset..]))
}

fn post_store_review(store: &DecisionStore, payload: &Map<String, Value>, approve: bool) -> WriteRes {
    let (eid, filter_type) = (trim_str(payload.get("id")), opt_trim(payload, "type"));
    let _guard = lock_rel(store, "store/.store.lock")?;
    let store_dir = store.global_dir().join("store");
    let mut hits = Vec::new();
    for sub in STORE_SUBDIRS {
        let singular = sub.trim_end_matches('s');
        if filter_type.is_some_and(|ft| ft != singular && ft != sub) { continue; }
        let Ok(rd) = fs::read_dir(store_dir.join(sub)) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
        files.sort();
        for f in files {
            let Some(bytes) = read_regular(&f, store.max_bytes()).map_err(e503)? else { continue };
            let text = String::from_utf8(bytes).map_err(|_| e503(format!("{} is not valid UTF-8", f.display())))?;
            let (mut fm_id, mut fm_type, mut fm_status, mut lines) = (String::new(), singular.to_owned(), String::new(), text.lines());
            if lines.next().map(str::trim) == Some("---") {
                for l in lines.take_while(|l| l.trim() != "---") {
                    if let Some((k, v)) = l.split_once(':') {
                        let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
                        match k.trim() { "id" => fm_id = val, "type" => fm_type = val, "status" => fm_status = val, _ => {} }
                    }
                }
            }
            let id_val = if fm_id.is_empty() { f.file_stem().and_then(|s| s.to_str()).unwrap_or("") } else { &fm_id };
            if id_val == eid { hits.push((f, fm_type, fm_status, text)); }
        }
    }
    if hits.is_empty() { return Err(e400(format!("no such store entry: {eid}"))); }
    if hits.len() > 1 { return Err(e400(format!("ambiguous store entry {eid}; specify type"))); }
    let (file_path, etype, status, text) = hits.remove(0);
    if status != "candidate" && status != "provisional" { return Err(e400(format!("entry {eid} is already {status}"))); }
    let (ts, retired_why) = (now_ts(), trim_str(payload.get("reason")).to_owned());
    let (new_status, by_k, ts_k) = if approve { ("live", "confirmed_by", "confirmed_ts") } else { ("retired", "retired_by", "retired_ts") };
    let mut updates = vec![("status", new_status.to_owned()), ("updated_ts", ts.clone()), (by_k, store.owner_name().to_owned()), (ts_k, ts)];
    if approve {
        if let Some(stmt) = opt_trim(payload, "statement") { updates.push(("statement", stmt.replace('\n', " "))); }
    } else if !retired_why.is_empty() { updates.push(("retired_why", retired_why.replace('\n', " "))); }
    let updated = rewrite_frontmatter(&text, &updates).ok_or_else(|| e503(format!("{} has unreadable frontmatter", file_path.display())))?;
    write_atomic_bytes(&file_path, updated.as_bytes(), 0o600)?;
    if approve { Ok(json!({"ok": true, "id": eid, "type": etype, "status": "live", "said": format!("Approved {eid}: it is live now.")})) }
    else { Ok(json!({"ok": true, "id": eid, "type": etype, "status": "retired", "retired_why": retired_why, "said": format!("Rejected {eid}: it is retired now.")})) }
}

fn post_task_comment(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (rid, text, fold_path) = (trim_str(payload.get("id")), trim_str(payload.get("text")), store.global_dir().join("task-fold.json"));
    let _guard = lock_rel(store, "task-fold.json.lock")?;
    let mut doc = read_json_opt(&fold_path, store.max_bytes()).map_err(e503)?.ok_or_else(|| e400(format!("no such task: {rid}")))?.0;
    let alt = format!("task/{}", rid.trim_start_matches('#'));
    let task = find_task_mut(&mut doc, rid, &alt)?.ok_or_else(|| e400(format!("no such task: {rid}")))?;
    let tid = task.get("id").and_then(Value::as_str).unwrap_or(&alt).to_owned();
    let mut comments = arr_clone(task.get("comments"));
    comments.push(json!({"ts": now_ts(), "ts_epoch": now_epoch(), "by": "owner", "author": store.owner_name(), "door": "web", "text": text}));
    let count = comments.len();
    task.insert("comments".into(), Value::Array(comments));
    write_json_atomic(&fold_path, &doc)?;
    Ok(json!({"ok": true, "id": tid, "comments": count, "said": format!("Commented on {tid}.")}))
}

fn post_toggle(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    if trim_str(payload.get("kind")) == "mode" {
        let (id, level) = (trim_str(payload.get("id")), trim_str(payload.get("action")));
        if !valid_word_token(id) || !matches!(level, "propose" | "act_and_notify" | "act_into_digest" | "act_and_log") {
            return Err(e400("an actuator id and level (propose, act_and_notify, act_into_digest, act_and_log) are required"));
        }
        let path = store.global_dir().join("actuators.json");
        let _guard = lock_rel(store, "actuators.json.lock")?;
        let mut doc = match read_json_opt(&path, store.max_bytes()).map_err(e503)? {
            Some((Value::Object(m), _)) => m,
            _ => return Err((503, json!({"error": "Outcome UNKNOWN: the resident actuator engine is unavailable", "code": "unknown"}))),
        };
        let row = doc.get_mut("actuators").and_then(Value::as_array_mut)
            .and_then(|arr| arr.iter_mut().filter_map(Value::as_object_mut).find(|r| r.get("id").and_then(Value::as_str) == Some(id)))
            .ok_or_else(|| e400(format!("unknown actuator {id}")))?;
        if row.get("allowed_levels").and_then(Value::as_array).is_some_and(|a| !a.iter().any(|v| v.as_str() == Some(level))) {
            return Err(e400(format!("level {level} is not allowed for {id}")));
        }
        row.insert("level".into(), json!(level));
        let because = prose_arg(payload.get("because"), 2000).unwrap_or_else(|| "actuators console switch".into());
        write_json_atomic(&path, &Value::Object(doc))?;
        append_settings_ledger(store, &format!("actuator.mode.{id}"), &json!(level), &because)?;
        return Ok(json!({"ok": true, "id": id, "level": level, "said": format!("Actuator {id} mode {level}. The engine's ledger records this explicit change, not a measured graduation.")}));
    }
    let (name, action) = (trim_str(payload.get("name")), trim_str(payload.get("action")));
    if !matches!(action, "on" | "off") { return Err(e400("name (an optional control) and action on|off are required")); }
    let expected = opt_bool(payload, "expected", "expected must be true or false")?;
    let spec = TOGGLES.iter().find(|t| t.name == name);
    let hook_member = name.strip_prefix("hook.").filter(|r| !r.is_empty() && valid_word_token(r));
    if spec.is_none() && hook_member.is_none() { return Err(e400(format!("{name} is not an optional control"))); }
    let _guard = lock_rel(store, "settings.json.lock")?;
    let before = read_toggle(store, name).map_err(|(_, why)| e400(why))?;
    let cur = &before["toggles"][name];
    if str_f(cur, "status") != Some("observed") { return Err(e503("Not set: the control's setting is UNKNOWN")); }
    if expected.is_some_and(|exp| cur.get("enabled").and_then(Value::as_bool) != Some(exp)) {
        return Err(e409(format!("{name} changed since the page read it; nothing was set"), "stale"));
    }
    let mut settings = read_settings_map(store).map_err(e503)?;
    let (key_written, val_written) = if let Some(spec) = spec {
        let v = match spec.on_str { Some(on_s) => json!(if action == "on" { on_s } else { "full" }), None => json!(action == "on") };
        settings.insert(spec.key.to_owned(), v.clone());
        (spec.key, v)
    } else if let Some(member) = hook_member {
        let mut rungs = str_array(settings.get("judge.rungs"));
        if action == "on" { if !rungs.iter().any(|r| r == member) { rungs.push(member.to_owned()); } } else { rungs.retain(|r| r != member); }
        let v = json!(rungs);
        settings.insert("judge.rungs".into(), v.clone());
        ("judge.rungs", v)
    } else { return Err(e400(format!("{name} is not an optional control"))); };
    let because = prose_arg(payload.get("because"), 2000).unwrap_or_else(|| "owner switch at his door".into());
    write_json_atomic(&store.global_dir().join("settings.json"), &Value::Object(settings))?;
    append_settings_ledger(store, key_written, &val_written, &because)?;
    let after = read_toggle(store, name).map_err(|(_, why)| e503(why))?;
    let enabled = after["toggles"][name]["enabled"].as_bool().unwrap_or(action == "on");
    Ok(json!({"ok": true, "said": format!("{name} is {}.", if enabled { "on" } else { "off" }), "toggles": after["toggles"]}))
}
