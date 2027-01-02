//! The one table of `POST /api/owner/*` Owner Door writes, and the helpers every route stands on.
//!
//! This file imports neither `owner_writes` nor `owner_writes_b2`: the routes and helpers that
//! meet here stand in it, and the two files that hold the rest import it (and never each other).
//! Every file read uses `owner_reads::read_regular` (`open_no_follow` + byte bound) and every
//! state update writes atomically via `fleetd_infra::fs::replace_atomic` under `LockGuard`.

use crate::decisions::DecisionStore;
use crate::owner_reads::read_json_opt;
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{open_no_follow, replace_atomic, LockGuard, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::{RevertOpts, SetOpts, WriteResult};
use fleetd_store::settings::{val, SettingsDuty};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) type WriteRes = Result<Value, (u16, Value)>;

const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(20);

pub(crate) fn e400(m: impl Into<String>) -> (u16, Value) { (400, json!({"error": m.into()})) }
pub(crate) fn e409(m: impl Into<String>, code: &str) -> (u16, Value) { (409, json!({"error": m.into(), "code": code})) }
pub(crate) fn e503(m: impl Into<String>) -> (u16, Value) { (503, json!({"error": m.into()})) }
pub(crate) fn now_iso() -> String { UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_else(|| "1970-01-01T00:00:00Z".into()) }
pub(crate) fn rand_hex6() -> String { random_bytes::<6>().map(|b| hex_encode(&b)).unwrap_or_else(|_| "000000000000".into()) }
pub(crate) fn trim_s(v: Option<&Value>) -> &str { v.and_then(Value::as_str).map(str::trim).unwrap_or("") }
pub(crate) fn plain_text(v: Option<&Value>, cap: usize) -> Option<String> {
    let s = v.and_then(Value::as_str)?.split_whitespace().collect::<Vec<_>>().join(" ");
    (!s.is_empty() && !s.starts_with('-') && s.len() <= cap).then_some(s)
}
pub(crate) fn check_keys(payload: &Map<String, Value>, allowed: &[&str]) -> Result<(), (u16, Value)> {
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
pub(crate) fn lock_for_wait(path: &Path, wait: Duration) -> Result<LockGuard, (u16, Value)> {
    lock_path_wait(&PathBuf::from(format!("{}.lock", path.display())), wait).map_err(e503)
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
pub(crate) fn edit_json_obj<F>(store: &DecisionStore, path: &Path, f: F) -> WriteRes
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
        // The guard kinds a turn he opened passes, what a guest's turn may do, the machines agents administer, cross-repo task grant scope, whose members count as members, whether a project's people answer its cards, which project's home shows this Fleet to him, which project's home may keep a private copy of his own talk with agents, where what he writes counts as typed here, whose members may sign in here, and console visitors are set by his own page alone (Guards).
        Some(_) if matches!(key, crate::guards_page::TURN_KEY | crate::guards_page::GUEST_KEY | crate::guards_page::HOSTS_KEY | crate::guards_page::GRANT_SCOPE_KEY | crate::guards_page::MEMBERS_KEY | fleetd_chat::owner_cards::PEOPLE_ANSWER | fleetd_line::LOOK_KEY | fleetd_line::OWN_TALK_KEY | fleetd_line::OWNER_WRITES_THERE | crate::linked::KEY | crate::people::KEY) => Ok(()),
        Some("seats.manage") if product.cat.entry(key).is_some_and(|e| e.get("choice").is_some()) => Ok(()),
        Some(grant) => Err(format!("{key} needs the {grant} grant: set it with `fleet settings set`")),
    }
}
/// One press as the one settings writer's write, as him: the value the key holds now, and the writer's line when that is
/// what it held.
pub(crate) fn set_setting(store: &DecisionStore, product: &Product, key: &str, value: &Value, opts: &SetOpts<'_>) -> Result<(Value, Option<String>), (u16, Value)> {
    write_answer(product.set_key(key, val::from_serde(value), store.owner_name(), opts, &owner_admit(product)), value)
}

/// The dedicated owner press may change only the global route. Keep generic writes and reverts unchanged.
pub(crate) fn configure_room_move(store: &DecisionStore, route: &str) -> Result<(), (u16, Value)> {
    const KEY: &str = "chat.room_move";
    if !route.is_empty() && room_move_route(route).is_none() { return Err(e400("invalid private room move route")); }
    let product = settings_product(store)?;
    let opts = SetOpts { because: "owner configured the private room move route", expected_version: Some(product.version().map_err(e503)?), ..SetOpts::default() };
    let admit = |canon: &str| if canon == KEY { Ok(()) } else { Err("not a room move route".to_owned()) };
    let value = json!(route);
    write_answer(product.set_key(KEY, val::from_serde(&value), store.owner_name(), &opts, &admit), &value).map(|_| ())
}

/// The keeper and its configuration press read the same single, private route.
pub fn room_move_route(word: &str) -> Option<(&str, &str, &str, &str)> {
    let (pair, old) = word.split_once(" from=")?;
    let (source, pair) = pair.split_once('=')?;
    let (site, target) = pair.split_once('#')?;
    fleetd_chat::shared_rooms::valid_move_route(source, old, site, target).then_some((source, old, site, target))
}

/// One press that takes this layer's own value of a key out, a trial's with what it replaced: the key reads what is beneath.
pub(crate) fn take_back(store: &DecisionStore, product: &Product, key: &str, project: Option<&str>, because: &str, version: i64) -> Result<(), (u16, Value)> {
    let opts = RevertOpts { project, because, expected_version: Some(version), drop_dose: true, to_default: true, ..RevertOpts::default() };
    write_answer(product.revert_keys(Some(&[key.to_owned()]), false, store.owner_name(), &opts, &owner_admit(product)), &Value::Null).map(|_| ())
}
pub(crate) fn write_answer(result: WriteResult, value: &Value) -> Result<(Value, Option<String>), (u16, Value)> {
    match result {
        WriteResult::Wrote { new_value, .. } => Ok((val::to_serde(&new_value), None)),
        WriteResult::Unchanged(line) => Ok((value.clone(), Some(line))),
        WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => Err(verb_refused(why)),
        WriteResult::UnknownKey(key) => Err(verb_refused(format!("{key} is not a settings key of this release"))),
        WriteResult::VersionConflict => Err(e409("the settings changed while this press was read; nothing was set", "stale")),
    }
}
pub(crate) fn verb_refused(why: String) -> (u16, Value) { (400, json!({"error": why, "code": "refused"})) }
pub(crate) fn valid_account_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}
pub(crate) fn valid_model_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 128 && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'@' | b'+' | b'-'))
}
pub(crate) fn is_real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}
pub(crate) fn first_json(said: &str) -> Option<Value> { serde_json::Deserializer::from_str(said).into_iter().next()?.ok() }

pub(crate) fn run_seat_verb(store: &DecisionStore, words: &[&str], not_done: &str) -> Result<(), (u16, Value)> {
    match ask_seat_verb(store, words, not_done)? {
        (0, _) => Ok(()),
        (_, said) => Err(said_refused(store, words, (not_done, false), &said)),
    }
}

/// A verb's refusal for the page. One it does not know is kept whole in [`crate::seat_refusal::KEPT_IN`], and the page's keeper is told.
pub(crate) fn said_refused(store: &DecisionStore, words: &[&str], (not_done, own): (&str, bool), said: &str) -> (u16, Value) {
    let (why, keep) = crate::seat_refusal::plain(said, own);
    let kept = if keep {
        let row = json!({"ts": now_iso(), "verb": words, "said": said});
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