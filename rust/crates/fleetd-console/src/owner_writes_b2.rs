//! Final 17 `POST /api/owner/*` Owner Door write handlers (Batch 2).
//!
//! Every file read uses `owner_reads::{read_regular, read_json_opt}` (symlink-safe, bounded,
//! fail-closed), every rewrite uses `fleetd_infra::fs::replace_atomic` under `LockGuard`, and
//! unknown fields in rewritten records round-trip untouched.

use crate::decisions::DecisionStore;
use crate::owner_reads::{
    fleet_home_root, load_pieces_off, load_pieces_table, now_epoch, read_json_opt, read_regular, read_settings_map,
    read_skill, read_toggle, reboot_agents, valid_word_token, validate_reboot_plan, STORE_SUBDIRS, TOGGLES,
};
use crate::owner_writes::{
    append_jsonl, e400, e409, e503, lock_path_raw as lock_path, now_iso as now_ts, owner_admit, owner_task_verb, task_or_refusal,
    plain_text as prose_arg, read_json_obj_or_empty, set_setting, settings_product, trim_s as trim_str, verb_refused,
    write_atomic_bytes, write_json_atomic, WriteRes,
};
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_seats::lifecycle::parse_until;
use fleetd_seats::wake::rest;
use fleetd_store::registry_bindings::registry_paths;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::SetOpts;
use fleetd_store::settings::{cli::parse_cli_value, shipmode, val};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const DEFAULT_ALLOW_KEYS: &[&str] = &["models.rank_gap"];
const OWNER_REST_LABEL: &str = "the owner door's rest";

pub(crate) fn handle_post(store: &DecisionStore, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
    let res = match path {
        "/api/owner/guard" => crate::guards_page::post(store, payload),
        "/api/owner/outward" => crate::outward::post(store, payload),
        "/api/owner/break-glass" => store.break_glass("press", payload.clone()).map_err(|why| e400(format!("Not done: {why}."))),
        "/api/owner/land/keep" => crate::veto::post_keep(store, payload),
        "/api/owner/land/take-out" => crate::veto::post_take_out(store, payload),
        "/api/owner/modules/loo" => post_modules_loo(store, payload),
        "/api/owner/modules/preset" => post_modules_preset(store, payload),
        "/api/owner/modules/switch" => post_modules_switch(store, payload),
        "/api/owner/piece" => post_piece(store, payload),
        "/api/owner/projects/state" => post_projects_state(store, payload),
        "/api/owner/projects/team" => post_projects_team(store, payload),
        "/api/owner/projects/add" => post_projects_add(store, payload),
        "/api/owner/projects/lead" => post_projects_lead(store, payload),
        "/api/owner/projects/account" => post_projects_account(store, payload),
        "/api/owner/prune" => post_prune(store, payload),
        "/api/owner/reboot-plan" => post_reboot_plan(store, payload),
        "/api/owner/seat" => post_seat(store, payload),
        "/api/owner/agents" => crate::stop_press::post(store, payload),
        "/api/owner/seat/rename" => post_seat_rename(store, payload),
        "/api/owner/settings" => post_settings(store, payload),
        "/api/owner/node" => post_node(store, payload),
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

pub(crate) fn valid_name_word(s: &str) -> bool {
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
    let door = fleetd_chat::store::ChatStore::new(store.chat_dir(), store.state_root());
    let tell = move |to: &str, text: &str, key: &str| -> Result<(), String> {
        let lane = door.resolve_dm_target(&fleetd_chat::store::dm_room(to)).map_err(|e| e.to_string())?;
        post_room(&door, &lane, text, key)
    };
    fleetd_seats::SeatsDuty::new(store.global_dir(), store.state_root(), Some(store.chat_dir().to_path_buf()))
        .with_seat_tell(std::sync::Arc::new(tell))
}
/// One keyed machine row into a room.
fn post_room(door: &fleetd_chat::store::ChatStore, room: &str, text: &str, key: &str) -> Result<(), String> {
    let seed = fleetd_chat::agreement::load_machine_seed(door).map_err(|e| format!("the machine key does not read: {e}"))?;
    fleetd_chat::post::machine_row(door, room, "bones", text, seed.as_ref(), Some(key)).map(|_| ()).map_err(|e| e.to_string())
}
fn base_state(baseline: &Map<String, Value>, p: &str) -> &'static str { if baseline.get(p).and_then(Value::as_str) == Some("off") { "off" } else { "on" } }
fn save_loo(store: &DecisionStore, doc: &Value, row: &Value) -> Result<(), (u16, Value)> {
    write_json_atomic(&store.global_dir().join(".state/modules-loo.json"), doc)?;
    append_jsonl(&store.global_dir().join(".state/modules-loo.jsonl"), row)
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

/// " It was red, set by you today 3:40pm.": the light a press took the place of; none when the scan's stood.
fn light_was(store: &DecisionStore, was: Option<&fleetd_infra::pyjson::PyJson>) -> Option<String> {
    use fleetd_infra::pyjson::PyJson;
    let was = was?;
    let colour = was.get("colour").and_then(PyJson::as_str)?;
    let by = was.get("by").and_then(PyJson::as_str).map(|by| format!(", set by {by}")).unwrap_or_default();
    let at = match was.get("ts") { Some(PyJson::Int(ts)) => format!(" {}", store.owner_time(ts)), _ => String::new() };
    Some(format!(" It was {colour}{by}{at}."))
}

/// The Projects page's form: the folder he typed goes to `fleet projects add`'s own code, which answers in its own words.
fn post_projects_add(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let Some(add) = store.project_add() else { return Err(verb_refused("Not done: no project can be added at this door".into())) };
    let added = add("add", payload.clone()).map_err(verb_refused)?;
    let name = str_f(&added, "name").unwrap_or_default();
    Ok(json!({"ok": true, "said": format!("{name} is added."), "at": format!("/projects?project={}", crate::pages_b2::qenc(name))}))
}

fn post_projects_lead(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let name = trim_str(payload.get("name"));
    if !valid_name_word(name) { return Err(e400("name is a project's name")); }
    let said = crate::project_lead::post(store, name, trim_str(payload.get("program"))).map_err(verb_refused)?;
    Ok(json!({"ok": true, "said": said, "at": format!("/projects?project={}", crate::pages_b2::qenc(name))}))
}

fn post_projects_account(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let name = trim_str(payload.get("name"));
    if !valid_name_word(name) { return Err(e400("name is a project's name")); }
    let said = crate::project_lead::post_account(store, name, trim_str(payload.get("ask"))).map_err(verb_refused)?;
    Ok(json!({"ok": true, "said": said, "at": format!("/projects?project={}", crate::pages_b2::qenc(name))}))
}

/// Put `seat` at the head of the project's team through the team press's own write: an agent joins a team as a builder.
pub(crate) fn make_lead(store: &DecisionStore, project: &str, seat: &str, family: &str) -> Result<(), String> {
    let global = store.global_dir();
    let policy = fleetd_seats::team::home_policy(global)?;
    let team = fleetd_seats::team::team_of(global, project, &policy)?;
    let (v, members) = team.map_or_else(|| (0, Vec::new()), |t| (t.v, t.members));
    let (field, word) = if members.iter().any(|m| m["seat"] == seat) { ("role", format!("{seat}:lead")) } else { ("add", format!("{seat}:lead:{family}")) };
    let mut press = Map::from_iter([("name".to_owned(), json!(project)), ("expect".to_owned(), json!(v)), ("reason".to_owned(), json!("the first lead, added from the project's page"))]);
    press.insert(field.to_owned(), json!([word]));
    post_projects_team(store, &press).map(|_| ()).map_err(|(_, why)| why["error"].as_str().unwrap_or("the team was not written").to_owned())
}

fn post_projects_state(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    use fleetd_store::registry_write::{set_state, Refusal, StateRequest};
    let (name, colour) = (trim_str(payload.get("name")), trim_str(payload.get("colour")));
    if !valid_name_word(name) || !matches!(colour, "green" | "yellow" | "orange" | "red" | "clear") {
        return Err(e400("name and a colour (green, yellow, orange, red, clear) are required"));
    }
    let reason = prose_arg(payload.get("reason"), 2000);
    if colour != "clear" && reason.is_none() { return Err(e400("a colour needs a reason: what decided it, and what would change it back")); }
    let link = store.global_dir().join("registry.json");
    // The publisher locks beside the file a linked registry.json points at.
    let projection = fleetd_infra::fs::shared_target(&link).map_err(|e| e503(format!("{}: {e}", link.display())))?;
    let authored = fleetd_seats::team::authored_path(store.global_dir());
    let req = StateRequest { name, colour, reason: reason.as_deref().unwrap_or_default(), by: store.owner_name(), apply: true };
    let said = match set_state(&projection, &authored, &req, std::time::Duration::from_secs(2)) {
        // The last press wins, so the answer says what it replaced: an old tab's press is not silent.
        Ok(change) => {
            let is = if colour == "clear" { format!("{name} has no light of yours now.") } else { format!("Project {name} is {colour} now.") };
            is + &light_was(store, change.was.as_ref()).unwrap_or_default()
        }
        Err(Refusal::Unchanged(_)) if colour == "clear" => format!("{name} has no light of yours to clear."),
        Err(Refusal::Unchanged(_)) => format!("{name} is already {colour} for that reason."),
        Err(Refusal::ValueError(why)) if why.contains("is held by a registry writer") => return Err(e503(format!("lock busy: {why}"))),
        Err(Refusal::ValueError(why)) => return Err(e400(why)),
    };
    Ok(json!({"ok": true, "name": name, "colour": colour, "said": said}))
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

fn post_projects_team(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    use fleetd_seats::team::{self, TeamWrite, WriteRefusal};
    let (name, reason, expect) = (trim_str(payload.get("name")), prose_arg(payload.get("reason"), 2000), payload.get("expect").filter(|v| !v.is_boolean()).and_then(Value::as_u64));
    let (Some(reason), Some(expect)) = (reason, expect) else {
        return Err(e400("name, expect (the version the card showed) and a reason are required"));
    };
    if !valid_name_word(name) { return Err(e400("name, expect (the version the card showed) and a reason are required")); }
    let (add, remove, role) = (parse_word_list(payload, "add")?, parse_word_list(payload, "remove")?, parse_word_list(payload, "role")?);
    let stand_ins = match payload.get("stand_ins").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let places = v.as_object().ok_or_else(|| e400("stand_ins holds a name for each place"))?;
            let mut names: Vec<&str> = places.values().filter_map(Value::as_str).filter(|n| !n.is_empty()).collect();
            names.dedup();
            Some(if names.is_empty() { "none".to_owned() } else { names.join(",") })
        }
    };
    let take_back = opt_bool(payload, "take_back", "take_back must be true or false")?.unwrap_or(false);
    if add.is_empty() && remove.is_empty() && role.is_empty() && stand_ins.is_none() && !take_back { return Err(e400("nothing to change: add, remove, role or stand_ins")); }
    let roles: Vec<String> = parse_seat_role_pairs(&role, "role")?.into_iter().map(|(s, r)| format!("{s}:{r}")).collect();
    let no_lead = match payload.get("no_lead") { None | Some(Value::Null) => false, Some(Value::Bool(b)) => *b, Some(_) => return Err(e400("no_lead must be true or false")) };
    let global = store.global_dir();
    let policy = team::home_policy(global).map_err(e503)?;
    // A team the reader cannot read (malformed) is replaced from no members; the writer checks the version it carries.
    let now = team::team_of(global, name, &policy).ok().flatten();
    let before = now.as_ref().and_then(|t| t.said.get("before")).and_then(Value::as_array).cloned();
    let base = now.map(|t| t.members).unwrap_or_default();
    let (members, no_lead) = if take_back {
        let before = before.ok_or_else(|| e400("There is no earlier team to go back to."))?;
        let none = !before.iter().any(|m| m["role"] == "lead");
        (before, none)
    } else {
        let mut members = team::edit(&base, &add, &remove, &roles).map_err(e400)?;
        stand_ins.map_or(Ok(()), |names| team::name_stand_ins(global, name, &mut members, &names)).map_err(e400)?;
        (members, no_lead)
    };
    let write = TeamWrite { key: name, expect: i64::try_from(expect).unwrap_or(i64::MAX), members: &members, by: store.owner_name(), reason: &reason, no_lead, wish: None, apply: true, lock_wait: std::time::Duration::from_secs(2) };
    match team::write_team(global, &write, &policy) {
        Ok(done) => {
            let (v, did) = (done.team.v, crate::pages_people_trace::team_press::did(&base, &done.team.members));
            // Named in it, each agent of the team, and each taken off it, reads it at its next step, past the bundle of notices.
            let named: BTreeSet<&str> = base.iter().chain(&done.team.members).filter_map(|m| m["seat"].as_str()).collect();
            let named = named.iter().map(|s| format!("@{s}")).collect::<Vec<_>>().join(" ");
            let text = format!("[FYI] [TEAM] {} {did} in {name}. fleet team {name} shows the team. {named}", store.owner_name());
            let chat = fleetd_chat::store::ChatStore::new(store.chat_dir(), store.state_root());
            let told = post_room(&chat, &team::room_of(global, name), &text, &format!("team/{name}@{v}"));
            let untold = told.err().map_or_else(String::new, |why| format!(" The agents were not told: {why}."));
            let lead = done.team.members.iter().find(|m| m["role"] == "lead").and_then(|m| m["seat"].as_str())
                .filter(|lead| base.iter().any(|m| m["seat"] == *lead && m["role"] != "lead" && m["stands_in"].is_i64()));
            let left = lead.map_or_else(String::new, |lead| format!(" {lead} was a stand-in and cannot stand in for itself, so {} now.", done.team.stand_ins().first().map_or_else(|| "nobody stands in".to_owned(), |next| format!("{next} is first"))));
            // The Team page lists every agent of the project, so one taken off whose own record still names it stays there.
            let stays: String = base.iter().filter_map(|m| m["seat"].as_str())
                .filter(|seat| !done.team.members.iter().any(|m| m["seat"] == *seat))
                .filter(|seat| read_json_opt(&store.state_root().join("seats").join(format!("{seat}.json")), 1 << 20).ok().flatten()
                    .is_some_and(|record| record.0.get("project").and_then(Value::as_str) == Some(name)))
                .map(|seat| format!(" {seat} still works in {name}, so it stays listed."))
                .collect();
            Ok(json!({"ok": true, "name": name, "team_v": v, "team": {"v": v, "members": done.team.members}, "lines": team::diff(&base, &done.team.members), "said": format!("You {did}.{stays}{left}{untold}")}))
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
    let others = match preset { "as-is" => "resume", "leads" | "down" => "down", _ => return Err(e400("the preset is one of as-is, down, leads")) };
    let seats_obj = payload.get("seats").and_then(Value::as_object).filter(|m| !m.is_empty()).ok_or_else(|| e400("each seat is resume, idle or down"))?;
    let (mut folded, mut clean_seats) = (HashSet::new(), Map::new());
    for (s, c) in seats_obj {
        let choice = c.as_str().filter(|v| matches!(*v, "resume" | "idle" | "down")).ok_or_else(|| e400("each seat is resume, idle or down"))?;
        if s.is_empty() || s.trim() != s || !folded.insert(s.to_ascii_lowercase()) { return Err(e400("each seat is resume, idle or down")); }
        clean_seats.insert(s.clone(), json!(choice));
    }
    read_json_opt(&path, store.max_bytes()).map_err(|why| e503(format!("Not saved: the record did not read ({why})")))?;
    // The one list the card offers, so a plan can name no seat the card does not show (an archived or retired agent is
    // neither shown nor nameable).
    let known_seats: BTreeSet<String> = reboot_agents(store).into_iter()
        .filter_map(|r| r.get("seat").and_then(Value::as_str).map(str::to_owned)).collect();
    if known_seats.is_empty() {
        return Err(e503("Not saved: the card lists no agent, so there is no seat to put in a plan"));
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

/// "archived" or "retired" when `seat` is one, read as the Agents page reads them (the standing archive record, the seat
/// record's `retired`), under any spelling he writes. Nobody reads what is sent to it until it is brought back. A record that
/// does not read proves neither. A `ChatStore`'s `global_dir` is the state root, its `fleet_global()` the global folder.
pub(crate) fn set_aside_word(global: &Path, state_root: &Path, seat: &str) -> Option<&'static str> {
    if matches!(fleetd_seats::record::archive_live(global, seat), Ok((Some(_), _))) { return Some("archived"); }
    let record = read_json_opt(&fleetd_seats::record::record_path(state_root, &seat.to_lowercase()), 1 << 20).ok().flatten()?;
    (record.0.get("retired") == Some(&Value::Bool(true))).then_some("retired")
}

pub(crate) fn run_seat_verb(store: &DecisionStore, words: &[&str], not_done: &str) -> Result<(), (u16, Value)> {
    match ask_seat_verb(store, words, not_done)? {
        (0, _) => Ok(()),
        (_, said) => Err(said_refused(store, words, (not_done, false), &said)),
    }
}

/// The owner's Resume or Relaunch press. The verb refuses a resting seat until `fleet seat rest SEAT --end`, which
/// stays an agent's step; his press is his word that the rest he sees ends, so it is ended here by the one
/// hand-ender and the verb runs next, in the same press. A closed seat's rest is left to the resume, which ends it
/// once the seat is up. A start that then fails leaves the rest ended, never written back: the press ended it, a
/// verb that timed out may still bring the seat up, and Rest is one press away.
fn press_start(store: &DecisionStore, guard: fleetd_infra::fs::LockGuard, seat: &str, action: &str, now: f64, was: Option<f64>) -> WriteRes {
    let cap = if action == "resume" { "Resume" } else { "Relaunch" };
    let (held, owners) = (fleetd_seats::wake::read::rest_record(store.global_dir(), seat), rest::owner_names(store.global_dir()));
    let resting = fleetd_seats::wake::policy::standing_rest(&held, seat, now, false, &owners).is_some();
    // A door with no verb bound ends no rest it could not follow with a start.
    if store.seat_verb().is_none() { ask_seat_verb(store, &[], "Not done")?; }
    let closed = action == "resume" && matches!(&held, fleetd_seats::wake::Reader::Read(r) if r.rest.get(rest::CLOSED).is_some_and(Value::is_object));
    let (mut ended, mut notes) = (None, Vec::new());
    if !closed && resting {
        let because = format!("the owner pressed {cap}");
        match seat_duty(store).rest_end_by_hand(seat, store.owner_name(), "owner", Some(&because), Some(&because), now).map_err(e503)? {
            fleetd_seats::duty::RestEndOutcome::Refused(asked) => {
                return Err(e409(format!("Not started: {}", asked.strip_prefix("fleet seat rest: ").unwrap_or(&asked)), "pane_at_question"));
            }
            fleetd_seats::duty::RestEndOutcome::Done(done) => {
                ended = done.was.as_ref().map(|was| rest_words(was, &owners));
                notes.extend(done.lines.into_iter().chain(done.notes));
            }
        }
    }
    // The verb takes the seat's own locks, so this door's is given back first.
    drop(guard);
    store.note_started(seat, now, was, None);
    let done = if action == "resume" { "started" } else { "restarted" };
    let took = |said: String| {
        let said = match &ended { Some(was) => format!("Ended the rest on {seat}; it was {was}. {said}"), None => said };
        Ok(json!({"ok": true, "seat": seat, "action": action, "said": said, "notes": notes}))
    };
    match ask_seat_verb(store, &["seat", action, seat], "Not done") {
        Ok((0, words)) if action == "relaunch" && [": queued", ": already queued"].iter().any(|w| words.contains(w)) => {
            store.note_started(seat, now, was, Some(done)); // the open page follows a queued restart too
            took(queued_said(store, seat))
        }
        Ok((0, words)) => {
            store.note_started(seat, now, was, Some(done));
            // An expert whose time had ended: his press opened it again, to a new end.
            if let Some((_, end)) = words.split_once(fleetd_seats::duty::OPEN_UNTIL) {
                let end = store.owner_time(end.lines().next().unwrap_or_default());
                return took(format!("{seat} is open again until {end}, with the goal it had. It is starting where it left off."));
            }
            took(if action == "resume" { format!("{seat} is starting where it left off. Its state here changes once it is up.") } else { format!("{seat} is restarting: a new process, the same conversation. Its state here changes once it is up.") })
        }
        Ok((_, words)) if action == "resume" && words.contains(&format!("{seat} {}", fleetd_seats::duty::ALREADY_LIVE)) => {
            took(format!("{seat} is already running, so nothing was started."))
        }
        Ok((_, words)) => {
            let not_done = if ended.is_some() { format!("Not done: {seat}'s rest has ended, but it did not start") } else { "Not done".to_owned() };
            Err(said_refused(store, &["seat", action, seat], (&not_done, false), &words))
        }
        Err((status, body)) if ended.is_some() => {
            let error = str_f(&body, "error").unwrap_or_default();
            Err((status, json!({"error": format!("{error} {seat}'s rest has ended."), "code": body["code"]})))
        }
        Err(unanswered) => Err(unanswered),
    }
}

/// What a relaunch waits for that is asked and has not come: its helpers, by their own list, else the end of its turn.
fn queued_said(store: &DecisionStore, seat: &str) -> String {
    use fleetd_seats::helperdoor::{self, Fate};
    let door = helperdoor::read(&store.state_root().join("seats"), seat).filter(helperdoor::Door::coming);
    let at_work = door.iter().flat_map(|d| &d.helpers).filter(|h| h.fate == Fate::Running).count();
    let until = door.and_then(|d| fleetd_seats::record::epoch_ts(d.until));
    let (Some(until), 1..) = (until, at_work) else {
        return format!("{seat} restarts when its turn is over, in about a minute if it is idle: a new process, the same conversation.");
    };
    let who = if at_work == 1 { "a helper of it is".to_owned() } else { format!("{at_work} of its helpers are") };
    format!("{seat} runs on, because {who} still running, and restarts by itself after that. It waits until {until}: a helper that still works then saves its work, stops with the restart and goes on after it.")
}

/// A rest in the words of the page ([`crate::seat_rest::plain`]).
fn rest_words(rec: &rest::RestRecord, owners: &[String]) -> String {
    let phrase = rest::phrase_named(rec, owners);
    crate::seat_rest::plain(&phrase).unwrap_or(phrase)
}

/// What his Rest press did, in the words of the page, from what [`fleetd_seats::atrest::at_rest`] found; and the reason in
/// its own words when it is not proven that the turn ended, which the page folds under Details.
fn rested(seat: &str, at: &Value) -> (String, Option<String>) {
    let (did, sure) = match str_f(at, "outcome").unwrap_or_default() {
        "stopped" => ("Its program was not running; Resume starts it.", true),
        "idle" => ("It was between turns. Its program stays open, and you can still talk to it.", true),
        "interrupted" => ("Its turn was ended. Its program stays open, and you can still talk to it.", true),
        "held" => ("Its program was already frozen and stays so: it cannot answer.", true),
        "frozen" => ("Its turn could not be ended, so its program is frozen: it cannot answer.", true),
        _ => ("It is not known that its turn has ended, so it may still be burning. Details says why.", false),
    };
    let label = format!("{OWNER_REST_LABEL}: ");
    let why = arr_clone(at.get("notes")).iter().filter_map(Value::as_str).chain(str_f(at, "sentence")).chain(str_f(at, "said"))
        .map(|w| w.strip_prefix(&label).unwrap_or(w)).collect::<Vec<_>>().join("\n");
    (format!("{seat} is at rest: messages of agents do not wake it until its rest ends. {did}"), (!sure && !why.is_empty()).then_some(why))
}

/// A verb's refusal for the page. One it does not know is kept whole in [`crate::seat_refusal::KEPT_IN`], and the page's keeper is told.
pub(crate) fn said_refused(store: &DecisionStore, words: &[&str], (not_done, own): (&str, bool), said: &str) -> (u16, Value) {
    let (why, keep) = crate::seat_refusal::plain(said, own);
    let kept = if keep {
        let row = json!({"ts": now_ts(), "verb": words, "said": said});
        let filed = append_jsonl(&store.state_root().join(crate::seat_refusal::KEPT_IN), &row).is_ok();
        let whole = if filed { format!("its whole words are among the last lines of {} in the front's state folder", crate::seat_refusal::KEPT_IN) } else { "its whole words could not be kept".to_owned() };
        match store.tell_keeper(&format!("the owner pressed `{}` on the console and was refused: {why}. {whole}. Cure what stopped him, and give this refusal its sentence in seat_refusal.rs.", words.join(" "))) {
            Some(keeper) => format!(". {keeper}, who keeps this page, has been told"),
            None if filed => ". The whole answer is kept on the computer fleet runs on".to_owned(),
            None => ". The whole answer could not be kept".to_owned(),
        }
    } else { String::new() };
    verb_refused(format!("{not_done}: {why}{kept}."))
}

/// The owner's seat verb's exit code and words, or why there are none: a door with no verb ran nothing.
pub(crate) fn ask_seat_verb(store: &DecisionStore, words: &[&str], not_done: &str) -> Result<(i64, String), (u16, Value)> {
    let verb = store.seat_verb().ok_or_else(|| verb_refused(format!("{not_done}: this door has no seat verb bound")))?;
    verb(words).ok_or_else(|| (503, json!({"error": "Outcome UNKNOWN: the command did not answer in time. Look at Seats before pressing again.", "code": "unknown"})))
}

fn post_seat(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (seat, action) = (trim_str(payload.get("seat")), trim_str(payload.get("action")));
    if !valid_word_token(seat) { return Err(e400("seat is not a valid seat name")); }
    if !matches!(action, "rest" | "end-rest" | "hold" | "unhold" | "resume" | "relaunch" | "model" | "archive" | "unarchive") {
        return Err(e400("action is rest, hold, unhold, resume, relaunch, model, end-rest, archive or unarchive"));
    }
    let seat_path = store.state_root().join("seats").join(format!("{seat}.json"));
    let _guard = lock_path(&store.state_root().join("seats/.seat-ops.lock")).map_err(e503)?;
    let was = load_seat_doc(store, &seat_path, seat)?.get("started_at").and_then(Value::as_f64);
    let (global, now) = (store.global_dir(), now_epoch() as f64);
    crate::seat_rest::import_legacy(store, now).map_err(e503)?;
    match action {
        "rest" | "hold" => {
            if let Some(word) = set_aside_word(global, store.state_root(), seat) {
                return Err(e409(format!("{seat} is {word}; there is nothing to rest."), "conflict"));
            }
            let because = if action == "hold" { rest::HOLD_BECAUSE.to_owned() } else { prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("because is the required reason for this rest"))? };
            let until = match payload.get("until") {
                None | Some(Value::Null) => None,
                Some(Value::String(u)) if u.trim().is_empty() => None,
                Some(Value::String(u)) => match parse_until(u, now, &crate::owner_reads::cap_zone(store)) { (Some(t), _) => Some(t), (None, _) => return Err(e400("Write how long, for example 30m, 2h or 1d.")) },
                _ => return Err(e400("until is a duration or UTC instant")),
            };
            // The last press wins, so the answer says what it replaced.
            let was = match fleetd_seats::wake::read::rest_record(global, seat) {
                fleetd_seats::wake::Reader::Read(old) if !rest::over(&old, now) => {
                    let until = old.until.map_or_else(|| "with no end".to_owned(), |t| format!("until {}", store.owner_time(&(t as i64).to_string())));
                    format!(" It had a rest {until}; this one replaces it.")
                }
                _ => String::new(),
            };
            let rec = rest::mark(global, seat, &because, store.owner_name(), "owner", until, now).map_err(|why| (409, json!({"error": why})))?;
            drop(_guard);
            let ((said, detail), notes, outcome) = match store.rest_door() {
                None => ((format!("Rest recorded for {seat}. Nothing was stopped: this door has no seat domain bound, so the record alone holds its wakers."), None), Vec::new(), Value::Null),
                Some(press) => {
                    let at = press(seat, true, OWNER_REST_LABEL);
                    let mut notes = arr_clone(at.get("notes"));
                    notes.extend(str_f(&at, "said").map(|s| json!(s)));
                    (rested(seat, &at), notes, at["outcome"].clone())
                }
            };
            Ok(json!({"ok": true, "seat": seat, "action": action, "until": until, "rest": rest::phrase_named(&rec, &rest::owner_names(global)), "at_rest": outcome, "said": said + &was, "detail": detail, "notes": notes}))
        }
        "end-rest" | "unhold" => {
            // THE PANE IS READ BEFORE A HOLD ENDS: a rest ended while the pane stands on its CLI's own question lets the next
            // wake's Enter pick an option. `fleet seat rest --end` runs the same hand-ender, which also takes back the seat's
            // unread rest note and releases a wall door's hold, so the two doors cannot differ.
            let duty = seat_duty(store);
            match duty.rest_end_by_hand(seat, store.owner_name(), "owner", None, None, now).map_err(e503)? {
                fleetd_seats::duty::RestEndOutcome::Refused(asked) => Err(e409(asked, "pane_at_question")),
                fleetd_seats::duty::RestEndOutcome::Done(done) => {
                    let said = std::iter::once(match &done.was {
                        Some(was) => format!("Ended the rest on {seat}; it was {}. This started no program.", rest_words(was, &rest::owner_names(global))),
                        None => format!("No rest stood on {seat}; nothing changed."),
                    }).chain(done.lines).chain(done.notes).collect::<Vec<_>>().join(" ").replace("fleet seat rest: ", "");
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
        "resume" | "relaunch" => press_start(store, _guard, seat, action, now, was),
        "model" => {
            // The verb checks the name, the seat's recipe and the window, and takes the seat's own locks.
            let model = trim_str(payload.get("model"));
            if model.is_empty() || model.starts_with('-') || model.len() > 200 { return Err(e400("model is the name of a model")); }
            drop(_guard);
            let because = format!("{} asked for it on the console", store.owner_name());
            match ask_seat_verb(store, &["seat", "model", seat, model, "--because", &because], "Not done")? {
                (0, said) => Ok(json!({"ok": true, "seat": seat, "action": action, "said": model_said(seat, &said)})),
                (_, said) => Err(said_refused(store, &["seat", "model", seat, model], ("Not done", true), &said)),
            }
        }
        _ => Err(e400("invalid action")),
    }
}

/// What `fleet seat model SEAT MODEL` did, for him: whether the running session moved, or when it will. The verb records the
/// model in every case it answers 0.
fn model_said(seat: &str, said: &str) -> String {
    let model = said.split_once("launch model is ").and_then(|(_, rest)| rest.split([' ', ';']).next()).filter(|m| !m.is_empty()).unwrap_or("that model");
    if said.contains("already recorded as its launch model") { return format!("Nothing changed: {seat} already starts on that model."); }
    if said.contains("deferred to the next compact boundary") {
        return format!("{seat} moves to {model} when its session is next compacted: the new model may not hold all the session carries now.");
    }
    if let Some((_, rest)) = said.split_once("live model not switched yet (") {
        let why = rest.split_once("); its launch record").map_or(rest, |(why, _)| why);
        return format!("{seat} starts on {model} from its next start. The session running now was not switched ({why}): press again when its turn is over.");
    }
    // One line, beside the reason he gave: the line it is launched by moved, and nothing was typed into a running session.
    if said.lines().filter(|l| !l.contains(" asked for it because ")).count() < 2 { return format!("{seat} runs {model} from its next start. Relaunch starts it now."); }
    format!("{seat} runs {model} now.")
}

/// One sentence of a rename: the new name and what moved with it, each part only when the verb's words name it. They are
/// written for a terminal, so the page folds them under this as the detail.
fn rename_said(seat: &str, new: &str, apply: bool, words: &str) -> String {
    if words.lines().next().is_some_and(|l| l.contains(": already renamed")) { return format!("{seat} was already renamed to {new}. Nothing changed."); }
    let line = |key: &str| words.lines().find_map(|l| l.trim().strip_prefix(key)).unwrap_or("no");
    let mut moved: Vec<String> = Vec::new();
    match line("open tasks: ").parse::<u64>().unwrap_or(0) { 0 => {}, 1 => moved.push("1 open task".into()), n => moved.push(format!("{n} open tasks")) }
    if !line("key: ").starts_with("no") { moved.push("its key".into()); }
    if !line("chat: ").starts_with("no") { moved.push("its rooms".into()); }
    let last = moved.pop().map(|last| if moved.is_empty() { last } else { format!("{} and {last}", moved.join(", ")) });
    let (is, did) = if apply { ("is now", "moved") } else { ("would become", "would move") };
    let mut said = format!("{seat} {is} {new}.");
    if let Some(all) = last { said.push_str(&format!(" {} {did}.", all.replacen("its", "Its", usize::from(all.starts_with("its"))))); }
    if !apply { said.push_str(" Nothing is changed yet."); }
    if line("pane: ").starts_with("NOT retitled") { said.push_str(" Its window keeps the old title until its next start."); }
    if words.lines().any(|l| l.trim().starts_with("authority: ") && l.contains(": NOT held")) { said.push_str(" A rename now would be refused: the details name the right it lacks."); }
    said
}

fn post_seat_rename(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (seat, new) = (trim_str(payload.get("seat")), trim_str(payload.get("new")));
    if !valid_word_token(seat) || !valid_word_token(new) {
        return Err(e400("Each name must start with an English letter or digit. Use 1 to 64 letters, digits, dots, underscores or hyphens, with no two dots together."));
    }
    let apply = opt_bool(payload, "apply", "apply is true or false")?.unwrap_or(false);
    let mut words = vec!["seat", "rename", seat, new];
    if apply { words.push("--apply"); }
    match ask_seat_verb(store, &words, "Not done")? {
        (0, said) => Ok(json!({"ok": true, "apply": apply, "seat": seat, "new": new, "said": rename_said(seat, new, apply, &said), "detail": said})),
        // Rename::apply emits this exact first line only after all four reversible steps commit.
        (1, said) if apply && said.lines().next() == Some(format!("fleet seat rename {seat} {new}: renamed").as_str()) => {
            Ok(json!({"ok": true, "apply": true, "seat": seat, "new": new, "said": rename_said(seat, new, true, &said), "detail": said, "warning": true}))
        }
        (rc, said) if said.trim().is_empty() => Err(e503(format!("Rename exited {rc}. Check Seats before trying again."))),
        (_, said) => Err(said_refused(store, &words, ("Not done", true), &said)),
    }
}

fn allowed_door_settings_keys(store: &DecisionStore) -> Result<BTreeSet<String>, (u16, Value)> {
    let mut keys: BTreeSet<String> = DEFAULT_ALLOW_KEYS.iter().map(|s| (*s).to_owned()).collect();
    if let Some((Value::Object(doc), _)) = read_json_opt(&store.global_dir().join("owner_door_early_keys.json"), store.max_bytes()).map_err(e503)? {
        if let Some(map) = doc.get("keys").and_then(Value::as_object) { keys.extend(map.keys().cloned()); }
    }
    Ok(keys)
}

/// Whether this text was meant as a list in brackets and is none. The verb would cut it at its commas and keep the pieces,
/// quotation marks and all, which is what one mark lost or made round on a phone's keyboard comes to.
pub(crate) fn broken_list(raw: &str) -> bool {
    let raw = raw.trim();
    (raw.starts_with(['[', '"', '\u{201c}', '\u{201d}']) || raw.ends_with([']', '"', '\u{201c}', '\u{201d}']))
        && !serde_json::from_str::<Value>(raw).is_ok_and(|v| v.is_array())
}

fn post_settings(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    if payload.contains_key("member") { return crate::spend::press(store, payload); }
    // A press of the Choices page names the version he saw.
    if payload.contains_key("expected") { return crate::choices_page::press(store, &settings_product(store)?, payload); }
    let (key, because) = (trim_str(payload.get("key")), prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("key, value (as the verb takes it) and because are required"))?);
    if !valid_word_token(key) { return Err(e400("key, value (as the verb takes it) and because are required")); }
    let raw = match payload.get("value") {
        Some(Value::String(s)) if !s.starts_with('-') && s.len() <= 4000 => s.clone(),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => v.to_string(),
        _ => return Err(e400("key, value (as the verb takes it) and because are required")),
    };
    let project = match payload.get("project") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if p.trim().is_empty() => None,
        Some(Value::String(p)) if valid_word_token(p.trim()) => Some(p.trim()),
        _ => return Err(e400("project is a project name")),
    };
    // A mistyped name would keep a value that no project ever reads. A computer that lists no projects is not asked.
    if let Some(name) = project {
        let listed = read_json_opt(&store.global_dir().join("registry.json"), store.max_bytes()).map_err(e503)?;
        if listed.as_ref().and_then(|(doc, _)| doc["projects"].as_object()).is_some_and(|all| !all.contains_key(name)) {
            return Err(e400(format!("No project here is named {name}. Nothing was changed.")));
        }
    }
    let mut product = settings_product(store)?;
    product.projects_root = Some(fleet_home_root(store).unwrap_or(store.state_root()).to_path_buf());
    let held = product.cat.resolve_key(key).and_then(|k| product.cat.entry(k));
    let grant = held.and_then(|e| e.get("authority")).and_then(|a| a.get("write")).and_then(val::Value::as_str);
    if let Some(grant) = grant {
        return Err((400, json!({"error": format!("{key} steers who may do what ({grant}): set it with `fleet settings set`"), "code": "not_at_this_door"})));
    }
    if held.is_none() && !allowed_door_settings_keys(store)?.contains(key) {
        return Err((400, json!({"error": format!("CLI-only: {key} is not on the owner-door list"), "code": "not_at_this_door"})));
    }
    let kind = product.cat.resolve_key(key).and_then(|k| product.cat.entry(k)?.get("type")?.as_str()).unwrap_or("text");
    let value = val::to_serde(&parse_cli_value(kind, &raw, false));
    if kind == "words" && broken_list(&raw) {
        return Err(e400("That list does not read: a bracket or a straight quotation mark is missing. Nothing was changed."));
    }
    // His page shows him the whole list, in the field or beside Put it back, so his press means that list: other writers'
    // words that are not in it leave, and the answer names them.
    let opts = SetOpts { project, because: &because, follow_default: true, refuse_clear: true, replace: true, ..SetOpts::default() };
    let reads = || product.lookup(key, project).map(|(v, _)| val::to_serde(&v)).unwrap_or_default();
    let before = reads();
    let ends = || project.is_none() && product.lookup(key, None).is_some_and(|(_, source)| crate::pages_tail::end_of(&source).is_some());
    let ended = ends();
    let canon = product.cat.resolve_key(key).unwrap_or(key);
    let prior = fleetd_store::settings::swings::changes_of(&product.changes_path(), product.name, canon, project);
    let (value, unchanged) = set_setting(store, &product, key, &value, &opts)?;
    // The verb's own line speaks of its options; he pressed a button.
    // A key with a title of its own is answered in it, with the value it has now.
    let title = held.and_then(|e| e.get("title")).and_then(val::Value::as_str);
    let said = unchanged.map(|_| format!("{} already had this value{}. Nothing was changed.", title.unwrap_or(key), project.map_or_else(String::new, |p| format!(" for {p}"))))
        .or_else(|| Some(format!("{} is now {}.", title?, reads().as_str()?)))
        .unwrap_or_else(|| format!("Set {key}{}.{}", project.map_or_else(String::new, |p| format!(" for {p} only")), if kind == "words" { left_the_list(&before, &reads()) } else { String::new() }));
    let gone = if ended && !ends() { " Its end time is gone: it stays until somebody changes it." } else { "" };
    let default = product.cat.entry(canon).and_then(|e| e.get("default")).map_or(Value::Null, val::to_serde);
    let same = |held: &Value| match (held.as_f64(), value.as_f64()) { (Some(a), Some(b)) => a == b, _ => *held == value };
    let stood = fleetd_store::settings::swings::stood_before(&prior, &default, canon, same).filter(|_| title.is_none())
        .map_or_else(String::new, |line| format!(" {}.", line.trim()));
    Ok(json!({"ok": true, "key": key, "value": value, "said": format!("{said}{gone}{stood}")}))
}

/// The words a saved list no longer holds, as his answer names them.
fn left_the_list(had: &Value, has: &Value) -> String {
    let words = |v: &Value| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    let has = words(has);
    let left: Vec<String> = words(had).into_iter().filter(|w| !has.contains(w)).map(|w| format!("“{w}”")).collect();
    if left.is_empty() { String::new() } else { format!(" Taken out: {}.", left.join(", ")) }
}

fn post_ship_mode(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (project, mode) = (trim_str(payload.get("project")), trim_str(payload.get("mode")));
    let because = prose_arg(payload.get("because"), 2000).ok_or_else(|| e400("project, mode (fast or gated) and because are required"))?;
    if !valid_word_token(project) || !matches!(mode, "fast" | "gated") {
        return Err(e400("project, mode (fast or gated) and because are required"));
    }
    let hours = match payload.get("hours") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_f64().filter(|h| h.is_finite() && *h > 0.0).ok_or_else(|| e400("hours is a positive number"))?),
    };
    let most = shipmode::FAST_HOURS_MAX;
    if mode == "fast" && hours.is_some_and(|h| h > most) {
        return Err(e400(format!("Not saved: fast can run for at most {most} hours, about a year. Give fewer hours.")));
    }
    let product = settings_product(store)?;
    let (projection, authored) = registry_paths(store.state_root(), store.global_dir());
    let names = || shipmode::registered_names(&projection, &authored);
    let reader = shipmode::Reader { product: &product, names: Some(&names), now: Product::now_secs() };
    let (rc, lines) = shipmode::set_mode(&reader, project, mode, Some(&because), hours, Some(store.owner_name()), &owner_admit(&product));
    if rc != 0 { return Err(verb_refused(lines.join(" "))); }
    // The verb's first line says until when a fast word stands.
    let until = lines[0].split_once(" until ").map_or_else(String::new, |(_, at)| format!(" until {at}"));
    Ok(json!({"ok": true, "project": project, "mode": mode, "said": format!("Ship mode for {project} set to {mode}{until}.")}))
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
        return Ok(json!({"ok": true, "said": format!("Turned {name} {state}."), "path": cur_path, "new_path": new_path, "state": state, "at": format!("/configs?skill={}#form", crate::pages_b2::qenc(&new_path))}));
    }
    let trash = Path::new(str_f(&row, "home").unwrap_or("")).join(".trash");
    fs::create_dir_all(&trash).map_err(|e| e503(format!("cannot create .trash: {e}")))?;
    let base = Path::new(cur_path).file_name().and_then(|n| n.to_str()).unwrap_or(name);
    let dest = trash.join(format!("{}-{}-{base}", compact_stamp(), rand_hex4()));
    if fs::symlink_metadata(&dest).is_ok() { return Err(e409(format!("{} already exists; nothing was moved", dest.display()), "exists")); }
    fs::rename(cur_path, &dest).map_err(|e| e503(format!("cannot move skill to .trash: {e}")))?;
    let dest_str = dest.display().to_string();
    Ok(json!({"ok": true, "said": format!("Moved {name} to {dest_str}; moving it back puts it back."), "path": cur_path, "trash": dest_str, "at": "/configs"}))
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
    let (rid, text) = (trim_str(payload.get("id")), trim_str(payload.get("text")));
    let task = task_or_refusal(store, rid)?;
    let tid = task.get("id").and_then(Value::as_str).unwrap_or(rid);
    owner_task_verb(store, "task.comment", json!({"args": [tid, "--", text]}))?;
    // The count is the row's own, read back after the write.
    let count = crate::owner_reads::show_task(store, tid).ok().flatten().map(|row| arr_clone(row.get("comments")).len());
    Ok(json!({"ok": true, "id": tid, "comments": count, "said": format!("Commented on {tid}.")}))
}

fn post_node(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (node, action) = (trim_str(payload.get("node")), trim_str(payload.get("action")));
    if !valid_word_token(node) {
        return Err(e400("node is a box's name"));
    }
    let Some(verb) = store.node_verb() else {
        return Err(verb_refused("Not done: this door has no fab client bound, so the node verbs do not run here".into()));
    };
    match action {
        "down" => node_down(verb, node),
        "up" => node_up(verb, node),
        "free" => node_free(verb, node, trim_str(payload.get("reason"))),
        _ => Err(e400("action is free, down or up")),
    }
}

/// The first line a verb's own words carry, trimmed; "done" when it said nothing.
fn first_line(said: &str) -> String {
    said.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("done")
        .chars()
        .take(200)
        .collect()
}

/// What one node verb answered, as the press says it: its own first line, "done" on silence, "no answer" when it never ran.
fn verb_line(answer: &Option<(i64, String)>) -> String {
    match answer {
        None => "no answer".to_owned(),
        Some((_, said)) => first_line(said),
    }
}

fn said_detail(said: &str) -> Option<String> {
    said.lines().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(200).collect::<String>())
}

/// The detail one verb's own answer carries.
fn verb_detail(answer: &Option<(i64, String)>) -> Option<String> {
    answer.as_ref().and_then(|(_, said)| said_detail(said))
}

/// The detail the doors a press ran carry together, each under its own name; nothing when none had words.
fn verbs_detail(doors: &[(&str, &Option<(i64, String)>)]) -> Option<String> {
    let said: Vec<String> = doors.iter().filter_map(|(door, a)| verb_detail(a).map(|l| format!("{door}: {l}"))).collect();
    (!said.is_empty()).then(|| said.join("; "))
}

/// The owner door keeps only the sentence. The console adds its own Details fold when `detail` exists.
fn verb_refused_detail(why: String, detail: Option<String>) -> (u16, Value) {
    let (status, mut body) = verb_refused(format!("{why} Check Machines before trying again."));
    if let Some(detail) = detail {
        body["detail"] = Value::String(detail);
    }
    (status, body)
}

fn node_unknown() -> (u16, Value) {
    (503, json!({"error": "It is not known whether this was done: the build service did not answer in time. Look at Machines again before pressing twice.", "code": "unknown"}))
}

/// `fab down NODE`: the box is powered off and reads down until `up` brings it back.
fn node_down(verb: &crate::live::OwnerVerb, node: &str) -> WriteRes {
    match verb(&["down", node]) {
        None => Err(node_unknown()),
        Some((0, _)) => Ok(json!({"ok": true, "said": format!("{node} is down.")})),
        Some((_, said)) => Err(verb_refused_detail(format!("Not done: {node} was not switched off."), said_detail(&said))),
    }
}

/// `up`: the way back from `down`. `fab up` ends the hold only on a box that is on and ready, so `fab wake` powers it on first;
/// a box that was kept on, or that has no wake to send, is judged by `fab up` alone.
fn node_up(verb: &crate::live::OwnerVerb, node: &str) -> WriteRes {
    let woken = verb(&["wake", node]);
    match (&woken, verb(&["up", node])) {
        (_, Some((0, _))) => Ok(json!({"ok": true, "said": format!("{node} is on and takes work again.")})),
        (None, _) | (_, None) => Err(node_unknown()),
        (_, Some(up)) => Err(verb_refused_detail(format!("Not done: {node} still takes no work."), verbs_detail(&[("wake", &woken), ("up", &Some(up))]))),
    }
}

/// `free`: a drain hold goes back by its own door — `fab node return`'s probe, canary and generation — and a maintenance hold by `fab maint <node> clear`.
fn node_free(verb: &crate::live::OwnerVerb, node: &str, reason: &str) -> WriteRes {
    let returned = verb(&["node", "return", node]);
    let clear = returned
        .as_ref()
        .is_some_and(|(rc, said)| *rc == 0 || said.contains("under no drain hold"));
    let mut clear_args = vec!["maint", node, "clear"];
    if !reason.is_empty() {
        clear_args.extend_from_slice(&["--if-reason-prefix", reason]);
    }
    let cleared = clear.then(|| verb(&clear_args));
    let took = returned.as_ref().is_some_and(|(rc, _)| *rc == 0)
        || cleared.as_ref().is_some_and(|c| c.as_ref().is_some_and(|(rc, _)| *rc == 0));
    if took {
        // The door that had nothing to end is no news once the other ended the hold.
        let did = [Some(&returned), cleared.as_ref()].into_iter().flatten().filter(|a| a.as_ref().is_some_and(|(rc, _)| *rc == 0)).map(verb_line).collect::<Vec<_>>().join("; ");
        return Ok(json!({"ok": true, "said": format!("{node}: {did}")}));
    }
    if returned.is_none() || matches!(cleared, Some(None)) {
        return Err(node_unknown());
    }
    let doors: Vec<(&str, &Option<(i64, String)>)> = match &cleared {
        Some(c) => vec![("node return", &returned), ("maint clear", c)],
        None => vec![("node return", &returned)],
    };
    Err(verb_refused_detail(format!("Not done: {node} is not free yet."), verbs_detail(&doors)))
}

fn post_toggle(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let (name, action) = (trim_str(payload.get("name")), trim_str(payload.get("action")));
    if !matches!(action, "on" | "off") { return Err(e400("name (an optional control) and action on|off are required")); }
    let expected = opt_bool(payload, "expected", "expected must be true or false")?;
    let Some(spec) = TOGGLES.iter().find(|t| t.name == name) else { return Err(e400(format!("{name} is not an optional control"))) };
    // The writer takes the file's lock; the version refuses a write another settings write came before.
    let product = settings_product(store)?;
    let version = product.version().map_err(e503)?;
    let before = read_toggle(store, name).map_err(|(_, why)| e400(why))?;
    let cur = &before["toggles"][name];
    if str_f(cur, "status") != Some("observed") { return Err(e503("Not set: the control's setting is UNKNOWN")); }
    if expected.is_some_and(|exp| cur.get("enabled").and_then(Value::as_bool) != Some(exp)) {
        return Err(e409(format!("{name} changed since the page read it; nothing was set"), "stale"));
    }
    let on = action == "on";
    let value = spec.on_str.map_or(json!(on), |word| json!(if on { word } else { "off" }));
    let because = prose_arg(payload.get("because"), 2000).unwrap_or_else(|| "owner switch at his door".into());
    set_setting(store, &product, spec.key, &value, &SetOpts { because: &because, expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() })?;
    let after = read_toggle(store, name).map_err(|(_, why)| e503(why))?;
    let enabled = after["toggles"][name]["enabled"].as_bool().unwrap_or(on);
    // An automatic fix keeps his On while All automatic fixes is off, so "is off" alone would read as not saved.
    let said = if on && !enabled && after["toggles"][name]["value"] == json!(true) {
        "Saved. It stays off while All automatic fixes is off.".to_owned()
    } else {
        format!("{} is {}.", crate::pages_b1::switch_said(name), if enabled { "on" } else { "off" })
    };
    Ok(json!({"ok": true, "said": said, "toggles": after["toggles"]}))
}
